//! Blocked-by task dependencies (docs/superpowers/specs/2026-12-07-blocked-by-design.md), on
//! both backends: the links, the claim gate, the unblock notice and wake, and `waiting_on`
//! following a merged target.

use crate::common;

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::config::ServerConfig;
use axle::domain::{
    Actor, DeliveryStage, DependUntil, LinkKind, SessionId, Task, TaskEventKind, TaskId,
    TaskStatus, TurnState, WaitingOn, WakeChannel, WakeKind, WakeOutcome, WakeTrigger, short_id,
};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{
    BlockInput, Caller, ClaimOutcome, Completion, NewTask, TaskError, TaskService,
};
use axle::service::wake::WakeService;
use axle::store::{AttemptQuery, Reservation, StageMove, Store, UnblockRule};
use common::pausing_store::PausingStore;
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-12-07 9:00 UTC);
const PROJECT: &str = "github.com/acme/platform-infra";

struct Env {
    store: Arc<dyn Store>,
    clock: Arc<TestClock>,
    tasks: Arc<TaskService>,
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
    fn new(store: Arc<dyn Store>) -> Self {
        let clock = Arc::new(TestClock::new(T0));
        let cfg = config();
        let wake = Arc::new(WakeService::new(store.clone(), clock.clone(), &cfg));
        let tasks =
            Arc::new(TaskService::from_config(store.clone(), clock.clone(), &cfg).with_wake(wake));
        Self {
            store,
            clock,
            tasks,
        }
    }

    fn now(&self) -> OffsetDateTime {
        self.clock.now()
    }

    async fn session(&self, host: &str) -> Resolved {
        IdentityService::resolve(
            &*self.store,
            &*self.clock,
            IdentityInput {
                project_key: Some(PROJECT.to_string()),
                folder: None,
                host: host.into(),
                harness: "claude-code".into(),
                session: SessionId::new(),
                token: common::token(&*self.store).await,
            },
        )
        .await
        .unwrap()
    }

    /// Makes `s` wakeable, heartbeating now and idle for the last 10 s.
    async fn idle(&self, s: &Resolved) {
        self.store
            .report_turn(
                s.session.id,
                Some(TurnState::Idle),
                Some(WakeChannel::ClaudeSocket),
                self.now() - Duration::seconds(10),
            )
            .await
            .unwrap();
        self.store
            .touch_heartbeat(s.session.id, self.now())
            .await
            .unwrap();
    }

    async fn project(&self) -> axle::domain::ProjectId {
        self.store
            .upsert_project(PROJECT, PROJECT, self.now())
            .await
            .unwrap()
            .id
    }

    /// A task the human creates, blocked by `blocked_by`.
    async fn task(&self, title: &str, blocked_by: &[TaskId]) -> Task {
        self.clock.advance(Duration::seconds(1));
        let project_id = self.project().await;
        self.tasks
            .create(
                Caller::Human,
                NewTask {
                    project_id,
                    title: title.into(),
                    body: "details".into(),
                    blocked_by: blocked_by.to_vec(),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap()
    }

    async fn relate(
        &self,
        id: TaskId,
        add: &[(TaskId, LinkKind)],
        remove: &[TaskId],
    ) -> Result<Task, TaskError> {
        self.clock.advance(Duration::seconds(1));
        self.tasks.relate(Caller::Human, id, add, remove).await
    }

    async fn claim(&self, s: &Resolved, id: TaskId) -> Result<ClaimOutcome, TaskError> {
        self.tasks.claim(s, id).await
    }

    async fn claimable(&self, s: &Resolved) -> Vec<TaskId> {
        self.tasks
            .claimable(s, self.project().await, 50)
            .await
            .unwrap()
            .tasks
            .iter()
            .map(|t| t.id)
            .collect()
    }

    async fn pickup(&self) -> Vec<TaskId> {
        self.store
            .autonomy_open_tasks(self.project().await, self.now(), 50)
            .await
            .unwrap()
            .iter()
            .map(|t| t.id)
            .collect()
    }

    /// The task's own delivery stage reaches `merged` (its PR merged), through the store's
    /// stage move with the server's unblock rule.
    async fn merged(&self, id: TaskId) {
        self.clock.advance(Duration::seconds(1));
        let moved = self
            .store
            .advance_stage(&StageMove {
                task: id,
                to: DeliveryStage::Merged,
                implied: vec![DeliveryStage::InPr],
                signal_id: None,
                detail: None,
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
        assert!(moved.is_some(), "the stage moved");
    }

    /// `s` claims and completes `id` (no delivery stages: it is done).
    async fn done(&self, s: &Resolved, id: TaskId) {
        self.clock.advance(Duration::seconds(1));
        assert!(matches!(
            self.claim(s, id).await.unwrap(),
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

    async fn cancel(&self, id: TaskId) {
        self.clock.advance(Duration::seconds(1));
        self.tasks.cancel(Caller::Human, id).await.unwrap();
    }

    async fn unblocked_events(&self, id: TaskId) -> Vec<serde_json::Value> {
        self.store
            .task_events(id)
            .await
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == TaskEventKind::Unblocked)
            .map(|e| e.payload.unwrap_or_default())
            .collect()
    }

    /// New-task wake attempts for `task` with `outcome`.
    async fn new_task_wakes(&self, task: TaskId, outcome: WakeOutcome) -> u32 {
        self.store
            .count_wake_attempts(&AttemptQuery {
                kind: WakeKind::Wake,
                outcome,
                session: None,
                task: Some(task),
                from_agent: None,
                triggers: Some(vec![WakeTrigger::NewTask]),
                since: T0 - Duration::days(1),
                per_prompt: false,
            })
            .await
            .unwrap()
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
}

fn blocked_ids(e: &TaskError) -> Vec<String> {
    match e {
        TaskError::Blocked { by } => by.clone(),
        other => panic!("expected Blocked, got {other:?}"),
    }
}

store_matrix!(
    blockers_gate_claim_claim_next_claimable_and_pickup,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let agent = env.session("mac").await;
        let a = env.task("migrate the orders table", &[]).await;
        let b = env.task("read the new column", &[a.id]).await;
        assert_eq!(env.unsatisfied(b.id).await, [a.id]);

        // A direct claim names the blocker, read under the claim's lock.
        let err = env.claim(&agent, b.id).await.unwrap_err();
        assert_eq!(blocked_ids(&err), [short_id(a.id)]);
        let text = err.to_string();
        assert!(
            text.starts_with(&format!("blocked by {}: ", short_id(a.id))),
            "{text}"
        );
        assert!(!text.contains("orders table"), "no peer title: {text}");
        let still = env.store.get_task(b.id).await.unwrap().unwrap();
        assert_eq!(still.status, TaskStatus::Open);
        assert_eq!(still.owner_session_id, None);

        // Available work (`fetch_inbox`'s `available_tasks`) and pick up leave it out.
        assert_eq!(env.claimable(&agent).await, [a.id]);
        assert_eq!(env.pickup().await, [a.id]);

        // Claim next takes the blocker, then finds nothing.
        let next = env
            .tasks
            .claim_next(&agent, env.project().await)
            .await
            .unwrap()
            .expect("the blocker");
        assert_eq!(next.id, a.id);
        let other = env.session("linux").await;
        assert!(
            env.tasks
                .claim_next(&other, env.project().await)
                .await
                .unwrap()
                .is_none()
        );
        assert!(env.claimable(&other).await.is_empty());
        assert!(env.pickup().await.is_empty());

        // Once the blocker is done, every path offers it.
        let t = env
            .tasks
            .complete(
                &agent,
                a.id,
                Completion {
                    summary: "done".into(),
                    ..Completion::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(t.status, TaskStatus::Done);
        assert_eq!(env.claimable(&other).await, [b.id]);
        assert_eq!(env.pickup().await, [b.id]);
        let next = env
            .tasks
            .claim_next(&other, env.project().await)
            .await
            .unwrap()
            .expect("now free");
        assert_eq!(next.id, b.id);
    }
);

// axl-8e68901f: Plan this on a blocked backlog task plans it now; building still waits.
store_matrix!(
    a_plan_only_task_is_planned_past_its_blocker,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let holder = env.session("mac").await;
        let planner = env.session("linux").await;
        let a = env.task("migrate the orders table", &[]).await;
        assert!(matches!(
            env.claim(&holder, a.id).await.unwrap(),
            ClaimOutcome::Claimed(_)
        ));
        let b = env
            .tasks
            .create(
                Caller::Human,
                NewTask {
                    project_id: env.project().await,
                    title: "read the new column".into(),
                    body: "details".into(),
                    backlog: true,
                    blocked_by: vec![a.id],
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        env.tasks.plan_this(b.id).await.unwrap();
        assert_eq!(env.unsatisfied(b.id).await, [a.id], "still blocked");

        // Offered and claimed for planning past the open blocker.
        assert_eq!(env.claimable(&planner).await, [b.id]);
        let ClaimOutcome::Claimed(planning) = env.claim(&planner, b.id).await.unwrap() else {
            panic!("a plan-only claim passes its blocker");
        };
        assert_eq!(planning.status, TaskStatus::Planning);

        // Approval returns it to the backlog; after Start the blocker gates the build.
        let (_, plan) = env
            .tasks
            .propose_plan(&planner, b.id, "1. read it".into(), None)
            .await
            .unwrap();
        let back = env.tasks.approve_plan(b.id, plan.id).await.unwrap();
        assert_eq!(back.status, TaskStatus::Backlog);
        assert!(!back.plan_only);
        env.tasks.start(b.id).await.unwrap();
        let err = env.claim(&planner, b.id).await.unwrap_err();
        assert_eq!(blocked_ids(&err), [short_id(a.id)]);
        assert!(env.claimable(&planner).await.is_empty());

        // Once the blocker is done, the build is claimable.
        let t = env
            .tasks
            .complete(
                &holder,
                a.id,
                Completion {
                    summary: "done".into(),
                    ..Completion::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(t.status, TaskStatus::Done);
        assert!(matches!(
            env.claim(&planner, b.id).await.unwrap(),
            ClaimOutcome::Claimed(_)
        ));
    }
);

store_matrix!(
    a_blocker_is_satisfied_when_merged_done_or_cancelled,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let worker = env.session("mac").await;
        let taker = env.session("linux").await;
        let merged = env.task("merged blocker", &[]).await;
        let done = env.task("done blocker", &[]).await;
        let cancelled = env.task("cancelled blocker", &[]).await;
        let open = env.task("open blocker", &[]).await;
        let b1 = env.task("after merged", &[merged.id]).await;
        let b2 = env.task("after done", &[done.id]).await;
        let b3 = env.task("after cancelled", &[cancelled.id]).await;
        let b4 = env.task("after all", &[merged.id, open.id]).await;

        env.merged(merged.id).await;
        env.done(&worker, done.id).await;
        env.cancel(cancelled.id).await;

        for b in [&b1, &b2, &b3] {
            assert!(env.unsatisfied(b.id).await.is_empty(), "{}", b.title);
        }
        // A task with one blocker left stays gated, naming only that one.
        assert_eq!(env.unsatisfied(b4.id).await, [open.id]);
        let err = env.claim(&taker, b4.id).await.unwrap_err();
        assert_eq!(blocked_ids(&err), [short_id(open.id)]);

        for b in [&b1, &b2, &b3] {
            assert!(
                matches!(
                    env.claim(&taker, b.id).await.unwrap(),
                    ClaimOutcome::Claimed(_)
                ),
                "{}",
                b.title
            );
            env.tasks.release(&taker, b.id, None).await.unwrap();
        }

        // `task_get`'s view: satisfied flags in both directions.
        let deps = env.tasks.dependencies(b4.id).await.unwrap();
        let flags: Vec<(TaskId, bool)> = deps
            .blocked_by
            .iter()
            .map(|d| (d.other.id, d.satisfied))
            .collect();
        assert_eq!(flags, [(merged.id, true), (open.id, false)]);
        assert!(deps.blocks.is_empty());
        let deps = env.tasks.dependencies(open.id).await.unwrap();
        assert!(deps.blocked_by.is_empty());
        assert_eq!(deps.blocks.len(), 1);
        assert_eq!(deps.blocks[0].other.id, b4.id);
        assert!(!deps.blocks[0].satisfied);
    }
);

store_matrix!(
    unsatisfied_blockers_of_reads_many_tasks_at_once,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let agent = env.session("mac").await;
        let a = env.task("schema", &[]).await;
        let b = env.task("api", &[]).await;
        let c = env.task("client", &[a.id, b.id]).await;
        let d = env.task("docs", &[b.id]).await;
        let free = env.task("unrelated", &[]).await;
        let pairs = |rows: Vec<(TaskId, axle::store::Blocker)>| {
            rows.into_iter()
                .map(|(t, b)| (t, b.id, b.title))
                .collect::<Vec<_>>()
        };
        assert!(
            env.store
                .unsatisfied_blockers_of(&[])
                .await
                .unwrap()
                .is_empty()
        );
        let rows = pairs(
            env.store
                .unsatisfied_blockers_of(&[c.id, d.id, free.id, a.id])
                .await
                .unwrap(),
        );
        // Grouped by blocked task; each task's blockers oldest first, as the single read.
        let mut want = vec![
            (c.id, a.id, "schema".to_string()),
            (c.id, b.id, "api".to_string()),
            (d.id, b.id, "api".to_string()),
        ];
        want.sort_by_key(|(t, _, _)| t.to_string());
        let mut got = rows.clone();
        got.sort_by_key(|(t, _, _)| t.to_string());
        assert_eq!(got, want);
        for t in [c.id, d.id] {
            let mine: Vec<TaskId> = rows.iter().filter(|r| r.0 == t).map(|r| r.1).collect();
            assert_eq!(mine, env.unsatisfied(t).await);
        }

        // A merged blocker and a done one no longer count; nor does a cancelled one.
        env.merged(a.id).await;
        let rows = pairs(
            env.store
                .unsatisfied_blockers_of(&[c.id, d.id])
                .await
                .unwrap(),
        );
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert!(rows.iter().all(|r| r.1 == b.id));
        env.done(&agent, b.id).await;
        assert!(
            env.store
                .unsatisfied_blockers_of(&[c.id, d.id])
                .await
                .unwrap()
                .is_empty()
        );
        let e = env.task("later", &[free.id]).await;
        env.cancel(free.id).await;
        assert!(
            env.store
                .unsatisfied_blockers_of(&[e.id])
                .await
                .unwrap()
                .is_empty()
        );
    }
);

store_matrix!(the_blocks_alias_normalises_to_one_row, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let agent = env.session("mac").await;
    let a = env.task("api", &[]).await;
    let b = env.task("client", &[]).await;

    // "a blocks b" is stored as b blocked-by a.
    env.relate(a.id, &[(b.id, LinkKind::Blocks)], &[])
        .await
        .unwrap();
    let links = env.store.task_links(b.id).await.unwrap();
    assert_eq!(links.len(), 1);
    assert_eq!(
        (links[0].task_id, links[0].target_id, links[0].kind),
        (b.id, a.id, LinkKind::BlockedBy)
    );
    let labels = |rs: Vec<axle::service::tasks::RelatedTask>| {
        rs.iter()
            .map(|r| (r.other.id, r.label()))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        labels(env.tasks.related(a.id).await.unwrap()),
        [(b.id, "blocks")]
    );
    assert_eq!(
        labels(env.tasks.related(b.id).await.unwrap()),
        [(a.id, "blocked by")]
    );
    // The event names the link as seen from the task edited.
    let ev = env
        .store
        .task_events(a.id)
        .await
        .unwrap()
        .into_iter()
        .rfind(|e| e.kind == TaskEventKind::Related)
        .unwrap();
    let payload = ev.payload.unwrap();
    assert_eq!(payload["added"][0]["id"], b.id.to_string());
    assert_eq!(payload["added"][0]["kind"], "blocks");

    // The same link written from the other side changes nothing.
    let before = env.store.get_task(b.id).await.unwrap().unwrap();
    let after = env
        .relate(b.id, &[(a.id, LinkKind::BlockedBy)], &[])
        .await
        .unwrap();
    assert_eq!(after.version, before.version);
    assert_eq!(env.store.task_links(b.id).await.unwrap().len(), 1);

    assert!(matches!(
        env.claim(&agent, b.id).await,
        Err(TaskError::Blocked { .. })
    ));
    assert!(matches!(
        env.claim(&agent, a.id).await.unwrap(),
        ClaimOutcome::Claimed(_)
    ));
});

store_matrix!(self_links_and_cycles_are_refused, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let a = env.task("a", &[]).await;
    let b = env.task("b", &[a.id]).await;
    let c = env.task("c", &[b.id]).await;

    assert!(matches!(
        env.relate(a.id, &[(a.id, LinkKind::BlockedBy)], &[]).await,
        Err(TaskError::SelfLink)
    ));
    // a blocked-by c closes a -> c -> b -> a.
    let err = env
        .relate(a.id, &[(c.id, LinkKind::BlockedBy)], &[])
        .await
        .unwrap_err();
    assert!(
        matches!(err, TaskError::BlockCycle(t) if t == c.id),
        "{err:?}"
    );
    assert!(err.to_string().contains("would make a cycle"), "{err}");
    // So does the alias, written from the blocker's side: c blocks a.
    let err = env
        .relate(c.id, &[(a.id, LinkKind::Blocks)], &[])
        .await
        .unwrap_err();
    assert!(
        matches!(err, TaskError::BlockCycle(t) if t == c.id),
        "{err:?}"
    );
    // Nothing was written.
    assert!(env.unsatisfied(a.id).await.is_empty());
    assert_eq!(env.store.task_links(a.id).await.unwrap().len(), 1);
    // Replacing the pair's own link is no cycle: b blocks a, instead of b blocked-by a.
    env.relate(a.id, &[(b.id, LinkKind::BlockedBy)], &[])
        .await
        .unwrap();
    assert_eq!(env.unsatisfied(a.id).await, [b.id]);
    assert!(env.unsatisfied(b.id).await.is_empty());
});

store_matrix!(
    unrelate_clears_the_gate,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let agent = env.session("mac").await;
        let a = env.task("a", &[]).await;
        let b = env.task("b", &[a.id]).await;
        let c = env.task("c", &[a.id]).await;

        // From the blocked task's side.
        env.relate(b.id, &[], &[a.id]).await.unwrap();
        assert!(matches!(
            env.claim(&agent, b.id).await.unwrap(),
            ClaimOutcome::Claimed(_)
        ));
        // From the blocker's side.
        env.relate(a.id, &[], &[c.id]).await.unwrap();
        assert!(env.store.task_links(c.id).await.unwrap().is_empty());
        assert!(matches!(
            env.claim(&agent, c.id).await.unwrap(),
            ClaimOutcome::Claimed(_)
        ));
    }
);

store_matrix!(a_link_added_during_a_claim_has_one_winner, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let agent = env.session("mac").await;
    let a = env.task("blocker", &[]).await;
    let (mut claimed, mut refused) = (0, 0);
    for i in 0..12 {
        let b = env.task(&format!("race {i}"), &[]).await;
        let add = [(a.id, LinkKind::BlockedBy)];
        let link = env.tasks.relate(Caller::Human, b.id, &add, &[]);
        let claim = env.tasks.claim(&agent, b.id);
        let (link, claim) = tokio::join!(link, claim);
        link.unwrap();
        match claim {
            // The claim committed first: its update saw the task as created, and the
            // link came after it (the link bumps the version too).
            Ok(ClaimOutcome::Claimed(t)) => {
                assert_eq!(
                    t.version,
                    b.version + 1,
                    "the claim skipped a committed link"
                );
                claimed += 1;
            }
            // The link committed first, and the claim's guard saw it.
            Err(TaskError::Blocked { by }) => {
                assert_eq!(by, [short_id(a.id)]);
                let t = env.store.get_task(b.id).await.unwrap().unwrap();
                assert_eq!(t.status, TaskStatus::Open);
                refused += 1;
            }
            other => panic!("unexpected claim outcome {other:?}"),
        }
        assert_eq!(env.unsatisfied(b.id).await, [a.id]);
    }
    assert_eq!(claimed + refused, 12);
});

store_matrix!(the_unblock_notice_and_wake_fire_once, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let worker = env.session("worker").await;
    let watcher = env.session("watcher").await;
    let a = env.task("schema", &[]).await;
    let other = env.task("second blocker", &[]).await;
    let b = env.task("reader", &[a.id, other.id]).await;
    // Gated at creation: not announced.
    assert_eq!(env.new_task_wakes(b.id, WakeOutcome::Sent).await, 0);

    // One blocker done, one left: nothing yet.
    env.done(&worker, other.id).await;
    assert!(env.unblocked_events(b.id).await.is_empty());

    env.idle(&watcher).await;
    env.done(&worker, a.id).await;
    let events = env.unblocked_events(b.id).await;
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["blocked_by"], a.id.to_string());
    assert_eq!(events[0]["reached"], "done");
    // The note in the thread, to its creator (the task's thread).
    let thread = env.store.task_thread(b.id).await.unwrap();
    let note = thread
        .iter()
        .find(|m| m.subject.as_deref() == Some("unblocked"))
        .expect("the unblock note");
    assert!(
        note.body.contains("nothing blocks this task any more"),
        "{}",
        note.body
    );
    assert!(
        note.body.contains(&format!("blocker {} ", short_id(a.id))),
        "{}",
        note.body
    );
    assert!(
        !note.body.contains("schema"),
        "no peer title: {}",
        note.body
    );
    // The new-task wake reached the idle session.
    assert_eq!(env.new_task_wakes(b.id, WakeOutcome::Sent).await, 1);

    // A blocker merged and then cancelled releases once.
    let m = env.task("merges first", &[]).await;
    let c = env.task("after merge", &[m.id]).await;
    env.merged(m.id).await;
    let events = env.unblocked_events(c.id).await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["reached"], "merged");
    env.cancel(m.id).await;
    assert_eq!(env.unblocked_events(c.id).await.len(), 1);
    // The cancel went through the service: no second wake either.
    assert_eq!(env.new_task_wakes(c.id, WakeOutcome::Sent).await, 0);
    assert_eq!(env.new_task_wakes(c.id, WakeOutcome::Deferred).await, 0);
});

store_matrix!(
    waiting_on_a_task_unblocks_when_it_is_merged,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let owner = env.session("mac").await;
        let target = env.task("land the API", &[]).await;
        let waiter = env.task("use the API", &[]).await;
        assert!(matches!(
            env.claim(&owner, waiter.id).await.unwrap(),
            ClaimOutcome::Claimed(_)
        ));
        env.tasks
            .block_with(
                &owner,
                waiter.id,
                BlockInput {
                    ask: None,
                    options: None,
                    reason: Some("needs the API".into()),
                    waiting_on: Some(WaitingOn::Task(target.id)),
                    ..BlockInput::default()
                },
            )
            .await
            .unwrap();
        env.store
            .touch_heartbeat(owner.session.id, env.now())
            .await
            .unwrap();

        env.merged(target.id).await;
        let t = env.store.get_task(waiter.id).await.unwrap().unwrap();
        assert_eq!(t.status, TaskStatus::Claimed, "back to its live owner");
        assert_eq!(t.owner_session_id, Some(owner.session.id));
        let events = env.unblocked_events(waiter.id).await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["reached"], "merged");
        assert_eq!(events[0]["waiting_task_id"], target.id.to_string());
        let thread = env.store.task_thread(waiter.id).await.unwrap();
        assert!(
            thread
                .iter()
                .any(|m| m.body.contains("\"land the API\"") && m.body.contains("is merged")),
            "{thread:?}"
        );

        // Done later: nothing waits on it any more, so nothing fires again.
        env.cancel(target.id).await;
        assert_eq!(env.unblocked_events(waiter.id).await.len(), 1);
    }
);

store_matrix!(
    a_refused_cycle_keeps_the_pairs_existing_link,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.task("a", &[]).await;
        let b = env.task("b", &[]).await;
        let c = env.task("c", &[a.id]).await;
        // A and B are related; B is blocked by A through C (B -> C -> A).
        env.relate(a.id, &[(b.id, LinkKind::Relates)], &[])
            .await
            .unwrap();
        env.relate(b.id, &[(c.id, LinkKind::BlockedBy)], &[])
            .await
            .unwrap();
        let pair = |links: Vec<axle::domain::TaskLink>| {
            links
                .into_iter()
                .find(|l| l.other(a.id) == b.id)
                .map(|l| (l.task_id, l.target_id, l.kind, l.created_at))
        };
        let before = pair(env.store.task_links(a.id).await.unwrap());
        assert_eq!(
            before.map(|p| (p.0, p.1, p.2)),
            Some((a.id, b.id, LinkKind::Relates))
        );
        let a_before = env.store.get_task(a.id).await.unwrap().unwrap();

        // "A blocked-by B" would close A -> B -> C -> A: refused, and the relates link
        // between A and B is still there, unchanged.
        let err = env
            .relate(a.id, &[(b.id, LinkKind::BlockedBy)], &[])
            .await
            .unwrap_err();
        assert!(
            matches!(err, TaskError::BlockCycle(t) if t == b.id),
            "{err:?}"
        );
        assert_eq!(pair(env.store.task_links(a.id).await.unwrap()), before);
        // The same link through the alias, written from B's side ("B blocks A").
        let err = env
            .relate(b.id, &[(a.id, LinkKind::Blocks)], &[])
            .await
            .unwrap_err();
        assert!(
            matches!(err, TaskError::BlockCycle(t) if t == b.id),
            "{err:?}"
        );
        assert_eq!(pair(env.store.task_links(a.id).await.unwrap()), before);
        assert_eq!(pair(env.store.task_links(b.id).await.unwrap()), before);
        // Nothing else moved: no version bump, no event, A still claimable.
        let a_after = env.store.get_task(a.id).await.unwrap().unwrap();
        assert_eq!(a_after.version, a_before.version);
        assert!(env.unsatisfied(a.id).await.is_empty());
        assert_eq!(env.unsatisfied(b.id).await, [c.id]);
    }
);

store_matrix!(
    a_gated_sanctioned_task_is_neither_queued_nor_reservable,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let idle = env.session("idle").await;
        let a = env.task("blocker", &[]).await;
        env.clock.advance(Duration::seconds(1));
        let project_id = env.project().await;
        // The human's Start now: sanctioned, so it would be routed and queued.
        let b = env
            .tasks
            .create(
                Caller::Human,
                NewTask {
                    project_id,
                    title: "start now, but gated".into(),
                    body: "details".into(),
                    start_now: true,
                    blocked_by: vec![a.id],
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        assert!(b.sanctioned);
        env.idle(&idle).await;
        let reservation = |now: OffsetDateTime| Reservation {
            session: idle.session.id,
            task: Some(b.id),
            now,
            until: now + Duration::minutes(2),
            live_since: now - Duration::seconds(90),
            idle_before: now - Duration::seconds(5),
            new_job: true,
            claim_cap: 1,
            allow_unsanctioned: false,
        };

        let queued: Vec<TaskId> = env
            .store
            .list_queued(env.now())
            .await
            .unwrap()
            .iter()
            .map(|t| t.id)
            .collect();
        assert!(!queued.contains(&b.id), "gated: not queued");
        assert!(
            !env.store
                .reserve_session(&reservation(env.now()))
                .await
                .unwrap(),
            "gated: not reservable"
        );

        env.merged(a.id).await;
        env.idle(&idle).await;
        let queued: Vec<TaskId> = env
            .store
            .list_queued(env.now())
            .await
            .unwrap()
            .iter()
            .map(|t| t.id)
            .collect();
        assert!(queued.contains(&b.id), "free: queued {queued:?}");
        assert!(
            env.store
                .reserve_session(&reservation(env.now()))
                .await
                .unwrap(),
            "free: reservable"
        );
    }
);

store_matrix!(a_wait_on_a_merged_task_is_refused, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let owner = env.session("mac").await;
    let target = env.task("landed already", &[]).await;
    let waiter = env.task("wants it", &[]).await;
    assert!(matches!(
        env.claim(&owner, waiter.id).await.unwrap(),
        ClaimOutcome::Claimed(_)
    ));
    env.merged(target.id).await;
    let err = env
        .tasks
        .block_with(
            &owner,
            waiter.id,
            BlockInput {
                ask: None,
                options: None,
                reason: Some("needs it".into()),
                waiting_on: Some(WaitingOn::Task(target.id)),
                ..BlockInput::default()
            },
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, TaskError::WaitAlreadySatisfied(t, DependUntil::Merged) if t == target.id),
        "{err:?}"
    );
    assert_eq!(
        err.to_string(),
        format!(
            "{} is already merged or further; nothing to wait for (wait for a later stage with \
             `until`)",
            short_id(target.id)
        )
    );
    let t = env.store.get_task(waiter.id).await.unwrap().unwrap();
    assert_eq!(t.status, TaskStatus::Claimed, "nothing written");
});

store_matrix!(
    a_target_merging_while_the_wait_is_set_refuses_it,
    |store: Arc<dyn Store>| async move {
        let paused = PausingStore::new(store);
        let env = Env::new(paused.clone());
        let owner = env.session("mac").await;
        let target = env.task("merging now", &[]).await;
        let waiter = env.task("wants it", &[]).await;
        assert!(matches!(
            env.claim(&owner, waiter.id).await.unwrap(),
            ClaimOutcome::Claimed(_)
        ));
        // The service's check passes; the target merges before the store writes the wait.
        let mut hold = paused.pause_at("transition_task");
        let block = env.tasks.block_with(
            &owner,
            waiter.id,
            BlockInput {
                ask: None,
                options: None,
                reason: Some("needs it".into()),
                waiting_on: Some(WaitingOn::Task(target.id)),
                ..BlockInput::default()
            },
        );
        let merge = async {
            hold.reached().await;
            env.merged(target.id).await;
            hold.resume();
        };
        let (result, ()) = tokio::join!(block, merge);
        let err = result.unwrap_err();
        assert!(
            matches!(err, TaskError::WaitAlreadySatisfied(t, _) if t == target.id),
            "{err:?}"
        );
        let t = env.store.get_task(waiter.id).await.unwrap().unwrap();
        assert_eq!(t.status, TaskStatus::Claimed, "the wait was not written");
    }
);

store_matrix!(a_dependent_is_released_once_per_gating, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let worker = env.session("worker").await;
    let a = env.task("a", &[]).await;
    let c = env.task("c", &[]).await;
    let b = env.task("b", &[a.id, c.id]).await;

    // A merges: C still gates B, nothing is released.
    env.merged(a.id).await;
    assert!(env.unblocked_events(b.id).await.is_empty());
    // C is done: B is free, released once (naming C).
    env.done(&worker, c.id).await;
    let events = env.unblocked_events(b.id).await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["blocked_by"], c.id.to_string());
    // A is done later: B was never gated again, so nothing more.
    env.done(&worker, a.id).await;
    assert_eq!(env.unblocked_events(b.id).await.len(), 1);

    // A new blocker gates B again; its satisfaction releases B once more.
    let d = env.task("d", &[]).await;
    env.relate(b.id, &[(d.id, LinkKind::BlockedBy)], &[])
        .await
        .unwrap();
    assert_eq!(env.unsatisfied(b.id).await, [d.id]);
    env.clock.advance(Duration::seconds(1));
    env.cancel(d.id).await;
    let events = env.unblocked_events(b.id).await;
    assert_eq!(events.len(), 2, "{events:?}");
    assert_eq!(events[1]["blocked_by"], d.id.to_string());
    assert_eq!(events[1]["reached"], "cancelled");
});

/// `owner` claims `id` and blocks it waiting on `on`.
async fn wait_on(env: &Env, owner: &Resolved, id: TaskId, on: TaskId) -> Result<Task, TaskError> {
    assert!(matches!(
        env.claim(owner, id).await.unwrap(),
        ClaimOutcome::Claimed(_)
    ));
    env.tasks
        .block_with(
            owner,
            id,
            BlockInput {
                ask: None,
                options: None,
                reason: Some("waiting".into()),
                waiting_on: Some(WaitingOn::Task(on)),
                ..BlockInput::default()
            },
        )
        .await
}

store_matrix!(
    a_link_closing_a_cycle_through_a_wait_is_refused,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let owner = env.session("mac").await;
        let a = env.task("a", &[]).await;
        let b = env.task("b", &[]).await;
        // A waits on B; "B blocked-by A" would deadlock both.
        wait_on(&env, &owner, a.id, b.id).await.unwrap();
        let err = env
            .relate(b.id, &[(a.id, LinkKind::BlockedBy)], &[])
            .await
            .unwrap_err();
        assert!(
            matches!(err, TaskError::BlockCycle(t) if t == a.id),
            "{err:?}"
        );
        // The alias from A's side: "A blocks B".
        let err = env
            .relate(a.id, &[(b.id, LinkKind::Blocks)], &[])
            .await
            .unwrap_err();
        assert!(
            matches!(err, TaskError::BlockCycle(t) if t == a.id),
            "{err:?}"
        );
        assert!(env.store.task_links(b.id).await.unwrap().is_empty());
    }
);

store_matrix!(
    a_wait_closing_a_cycle_through_a_link_is_refused,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let owner = env.session("mac").await;
        let a = env.task("a", &[]).await;
        let b = env.task("b", &[a.id]).await;
        // B is blocked by A; A waiting on B would deadlock both.
        let err = wait_on(&env, &owner, a.id, b.id).await.unwrap_err();
        assert!(
            matches!(err, TaskError::WaitCycle(t) if t == b.id),
            "{err:?}"
        );
        let t = env.store.get_task(a.id).await.unwrap().unwrap();
        assert_eq!(t.status, TaskStatus::Claimed, "the wait was not written");
    }
);

store_matrix!(a_longer_mixed_chain_is_a_cycle_either_way, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let owner = env.session("mac").await;
    // A waits on B; B is blocked by C; C waits on D.
    let a = env.task("a", &[]).await;
    let c = env.task("c", &[]).await;
    let d = env.task("d", &[]).await;
    let b = env.task("b", &[c.id]).await;
    wait_on(&env, &owner, a.id, b.id).await.unwrap();
    wait_on(&env, &owner, c.id, d.id).await.unwrap();
    // D blocked-by A closes D -> A -> B -> C -> D.
    let err = env
        .relate(d.id, &[(a.id, LinkKind::BlockedBy)], &[])
        .await
        .unwrap_err();
    assert!(
        matches!(err, TaskError::BlockCycle(t) if t == a.id),
        "{err:?}"
    );
    // A wait closing a mixed chain: E is blocked by F, F waits on G; G waiting on E
    // closes G -> E -> F -> G.
    let f = env.task("f", &[]).await;
    let g = env.task("g", &[]).await;
    let e = env.task("e", &[f.id]).await;
    wait_on(&env, &owner, f.id, g.id).await.unwrap();
    let err = wait_on(&env, &owner, g.id, e.id).await.unwrap_err();
    assert!(
        matches!(err, TaskError::WaitCycle(t) if t == e.id),
        "{err:?}"
    );
    // An unrelated wait is still fine.
    let h = env.task("h", &[]).await;
    wait_on(&env, &owner, g.id, h.id).await.unwrap();
});

store_matrix!(the_link_cap_holds_for_a_new_tasks_blockers, |store: Arc<
    dyn Store,
>| async move {
    let paused = PausingStore::new(store);
    let env = Env::new(paused.clone());
    let x = env.task("busy blocker", &[]).await;
    for i in 0..19 {
        env.task(&format!("dependent {i}"), &[x.id]).await;
    }
    assert_eq!(env.store.task_links(x.id).await.unwrap().len(), 19);
    let project_id = env.project().await;
    let new = |title: &str| NewTask {
        project_id,
        title: title.into(),
        body: "details".into(),
        blocked_by: vec![x.id],
        ..NewTask::default()
    };

    // The first create passes the service's check and is held before its insert; the
    // second takes the 20th link meanwhile. Under the insert's lock the first is refused.
    let mut hold = paused.pause_at("insert_task");
    let first = env.tasks.create(Caller::Human, new("first"));
    let second = async {
        hold.reached().await;
        let t = env.tasks.create(Caller::Human, new("second")).await;
        hold.resume();
        t
    };
    let (first, second) = tokio::join!(first, second);
    second.unwrap();
    let err = first.unwrap_err();
    assert!(
        matches!(err, TaskError::TooManyLinks(t) if t == x.id),
        "{err:?}"
    );
    assert_eq!(env.store.task_links(x.id).await.unwrap().len(), 20);
    // Nothing of the refused task was written.
    let titles: Vec<String> = env
        .store
        .list_tasks(&axle::store::TaskFilter::default())
        .await
        .unwrap()
        .into_iter()
        .map(|t| t.title)
        .collect();
    assert!(!titles.iter().any(|t| t == "first"), "{titles:?}");

    // In sequence, the service refuses the next one before writing.
    let err = env
        .tasks
        .create(Caller::Human, new("third"))
        .await
        .unwrap_err();
    assert!(
        matches!(err, TaskError::TooManyLinks(t) if t == x.id),
        "{err:?}"
    );
});

store_matrix!(
    a_link_stamped_before_a_release_still_gates_again,
    |store: Arc<dyn Store>| async move {
        let paused = PausingStore::new(store);
        let env = Env::new(paused.clone());
        let a = env.task("a", &[]).await;
        let d = env.task("d", &[]).await;
        let b = env.task("b", &[a.id]).await;

        // The link "B blocked-by D" is stamped, then held before the store writes it; A is
        // cancelled meanwhile (releasing B, later than the link's stamp); then the link lands.
        let mut hold = paused.pause_at("relate_tasks");
        let add = [(d.id, LinkKind::BlockedBy)];
        let link = env.relate(b.id, &add, &[]);
        let release = async {
            hold.reached().await;
            env.clock.advance(Duration::seconds(5));
            env.cancel(a.id).await;
            hold.resume();
        };
        let (link, ()) = tokio::join!(link, release);
        link.unwrap();
        let events = env.unblocked_events(b.id).await;
        assert_eq!(events.len(), 1, "released by A: {events:?}");
        assert_eq!(env.unsatisfied(b.id).await, [d.id], "D gates B again");

        // D's satisfaction releases B again, exactly once.
        env.cancel(d.id).await;
        let events = env.unblocked_events(b.id).await;
        assert_eq!(events.len(), 2, "{events:?}");
        assert_eq!(events[1]["blocked_by"], d.id.to_string());
        env.cancel(b.id).await;
        assert_eq!(env.unblocked_events(b.id).await.len(), 2);
    }
);
