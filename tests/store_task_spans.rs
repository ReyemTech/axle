//! Task spans (`store::task_spans`): the timeline's intervals and points, written by the
//! changes they record. Agent work and blocks follow task events, owner waits mirror
//! `delivery_waits`, stages mark first arrivals, a PR's pushes, CI episodes and review
//! rounds follow its snapshots, CI writes and review marks, and delegations follow their
//! rows, on both backends.

use crate::common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::domain::{
    Actor, CiState, DeliveryStage, PrState, ReviewState, SessionId, TaskId, TaskStatus, WaitingOn,
};
use axle::service::delivery::DeliveryService;
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{BlockInput, Caller, Completion, NewTask, TaskService};
use axle::store::{
    CiWrite, DelegationActivity, DelegationDispatch, DelegationLaunch, PrSnapshot, ReviewMark,
    ReviewMarkWrite, ReviewWrite, SpanLane, SpanPage, StageMove, Store, TaskHint, TaskSpan,
};
use time::{Duration, OffsetDateTime, macros::datetime};

const T0: OffsetDateTime = datetime!(2026-11-01 12:00 UTC);

fn min(m: i64) -> OffsetDateTime {
    T0 + Duration::minutes(m)
}

struct Fixture {
    store: Arc<dyn Store>,
    clock: Arc<TestClock>,
    service: TaskService,
    delivery: DeliveryService,
    owner: Resolved,
}

async fn fixture(store: &Arc<dyn Store>) -> Fixture {
    let clock = Arc::new(TestClock::new(T0));
    let owner = IdentityService::resolve(
        &**store,
        &*clock,
        IdentityInput {
            project_key: Some("github.com/o/r".into()),
            host: "spans".into(),
            harness: "codex".into(),
            session: SessionId::new(),
            token: common::token(&**store).await,
            folder: None,
        },
    )
    .await
    .unwrap();
    let delivery = DeliveryService::new(store.clone(), clock.clone());
    delivery
        .set_stages(
            owner.project.as_ref().unwrap(),
            vec![DeliveryStage::InPr, DeliveryStage::Merged],
        )
        .await
        .unwrap();
    let service = TaskService::new(
        store.clone(),
        clock.clone(),
        Duration::days(14),
        Duration::days(14),
        Duration::seconds(90),
    );
    Fixture {
        store: store.clone(),
        clock,
        service,
        delivery,
        owner,
    }
}

type Shape = (
    SpanLane,
    String,
    OffsetDateTime,
    Option<OffsetDateTime>,
    String,
);

impl Fixture {
    async fn task(&self, plan: bool) -> TaskId {
        self.service
            .create(
                Caller::Human,
                NewTask {
                    project_id: self.owner.project.as_ref().unwrap().id,
                    title: "spans".into(),
                    requires_plan: Some(plan),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap()
            .id
    }

    async fn claim(&self, task: TaskId) {
        match self.service.claim(&self.owner, task).await.unwrap() {
            axle::service::tasks::ClaimOutcome::Claimed(_) => {}
            other => panic!("{other:?}"),
        }
    }

    async fn block(&self, task: TaskId, waiting_on: WaitingOn) {
        self.service
            .block_with(
                &self.owner,
                task,
                BlockInput {
                    ask: None,
                    options: None,
                    reason: Some("wait".into()),
                    waiting_on: Some(waiting_on),
                    ..BlockInput::default()
                },
            )
            .await
            .unwrap();
    }

    async fn spans(&self, task: TaskId) -> Vec<TaskSpan> {
        self.store.task_spans(task).await.unwrap()
    }

    async fn lane(&self, task: TaskId, lane: SpanLane) -> Vec<Shape> {
        self.spans(task)
            .await
            .into_iter()
            .filter(|s| s.lane == lane)
            .map(|s| (s.lane, s.kind, s.started_at, s.ended_at, s.label))
            .collect()
    }

    fn snap(&self, sha: &str) -> PrSnapshot {
        PrSnapshot {
            repo: "o/r".into(),
            number: 7,
            state: PrState::Open,
            title: "t".into(),
            head_ref: "feat/a".into(),
            head_sha: sha.into(),
            base_ref: "main".into(),
            default_branch: Some("main".into()),
            merged_at: None,
            merge_commit_sha: None,
            mergeable: Some("clean".into()),
            opened_at: None,
        }
    }

    async fn ci(&self, task: TaskId, sha: &str, state: CiState, at: OffsetDateTime) {
        self.store
            .set_ci(&CiWrite {
                task,
                repo: "o/r".into(),
                number: 7,
                head_sha: sha.into(),
                state,
                failing: Vec::new(),
                note: None,
                now: at,
            })
            .await
            .unwrap()
            .expect("the PR is at this head");
    }

    async fn mark(&self, task: TaskId, mark: ReviewMark, at: OffsetDateTime) -> bool {
        self.store
            .mark_review(&ReviewMarkWrite {
                task,
                repo: "o/r".into(),
                number: 7,
                mark,
                note: None,
                at,
            })
            .await
            .unwrap()
    }
}

fn s(lane: SpanLane, kind: &str, start: i64, end: Option<i64>, label: &str) -> Shape {
    (
        lane,
        kind.to_string(),
        min(start),
        end.map(min),
        label.to_string(),
    )
}

store_matrix!(work_and_blocks_follow_task_events, |store: Arc<
    dyn Store,
>| async move {
    use SpanLane::*;
    let f = fixture(&store).await;
    let task = f.task(false).await;
    f.claim(task).await;
    f.clock.advance(Duration::minutes(10));
    f.block(task, WaitingOn::Human).await;
    f.clock.advance(Duration::minutes(20));
    f.claim(task).await;
    f.clock.advance(Duration::minutes(5));
    f.block(task, WaitingOn::External("vendor".into())).await;
    f.clock.advance(Duration::minutes(5));
    // The wait moves to the owner: the agent's block ends, the owner's begins.
    f.block(task, WaitingOn::Human).await;
    f.clock.advance(Duration::minutes(5));
    f.claim(task).await;
    f.clock.advance(Duration::minutes(15));
    f.service
        .complete(
            &f.owner,
            task,
            Completion {
                summary: "done".into(),
                ..Completion::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        f.lane(task, Agent).await,
        [
            s(Agent, "work", 0, Some(10), "Agent working"),
            s(Agent, "work", 30, Some(35), "Agent working"),
            s(Agent, "blocked", 35, Some(40), "Blocked on external"),
            s(Agent, "block", 35, Some(35), "Blocked on external"),
            s(Agent, "work", 45, Some(60), "Agent working"),
        ]
    );
    // The blocks on the owner: a mark each, and the wait episodes Metrics reads.
    assert_eq!(
        f.lane(task, Owner).await,
        [
            s(Owner, "blocked_on_you", 10, Some(30), "Blocked on you"),
            s(Owner, "block", 10, Some(10), "Blocked on the owner"),
            s(Owner, "blocked_on_you", 40, Some(45), "Blocked on you"),
        ]
    );
    let waits = store.task_delivery_waits(task).await.unwrap();
    let owner = f.spans(task).await;
    for w in &waits {
        assert!(
            owner.iter().any(|s| s.kind == w.kind.as_str()
                && s.started_at == w.started_at
                && s.ended_at == w.ended_at),
            "{w:?} is mirrored"
        );
    }
});

store_matrix!(plan_waits_and_stages, |store: Arc<dyn Store>| async move {
    use SpanLane::*;
    let f = fixture(&store).await;
    let task = f.task(true).await;
    f.claim(task).await;
    f.clock.advance(Duration::minutes(5));
    let (_, plan) = f
        .service
        .propose_plan(&f.owner, task, "The plan".into(), None)
        .await
        .unwrap();
    f.clock.advance(Duration::minutes(25));
    f.service.approve_plan(task, plan.id).await.unwrap();
    assert_eq!(
        f.lane(task, Owner).await,
        [s(Owner, "plan_approval", 5, Some(30), "Plan approval")]
    );
    // Planning and building are one stretch of work.
    assert_eq!(
        f.lane(task, Agent).await,
        [s(Agent, "work", 0, None, "Agent working")]
    );
    f.delivery
        .link_pr(Caller::Human, task, "https://github.com/o/r/pull/7")
        .await
        .unwrap();
    f.clock.advance(Duration::minutes(10));
    let done = f
        .service
        .complete(
            &f.owner,
            task,
            Completion {
                summary: "done".into(),
                ..Completion::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(done.status, TaskStatus::Delivering);
    // The link reached `in_pr`; reaching it again marks nothing.
    for (stage, at) in [(DeliveryStage::InPr, 41), (DeliveryStage::Merged, 50)] {
        store
            .advance_stage(&StageMove {
                task,
                to: stage,
                implied: vec![],
                signal_id: None,
                detail: None,
                actor: Actor::Human,
                token: None,
                now: min(at),
                unblock: None,
            })
            .await
            .unwrap();
    }
    assert_eq!(
        f.lane(task, Delivery).await,
        [
            s(Delivery, "in_pr", 30, Some(30), "Reached in pr"),
            s(Delivery, "merged", 50, Some(50), "Reached merged"),
        ]
    );
    // Completing into delivery opens the delivering stretch; the last stage ends it.
    assert_eq!(
        f.lane(task, Agent).await,
        [
            s(Agent, "work", 0, Some(40), "Agent working"),
            s(Agent, "delivering", 40, Some(50), "Delivering"),
        ]
    );
});

store_matrix!(
    pushes_ci_and_review_rounds,
    |store: Arc<dyn Store>| async move {
        use SpanLane::*;
        let f = fixture(&store).await;
        let task = f.task(false).await;
        f.delivery
            .link_pr(Caller::Human, task, "https://github.com/o/r/pull/7")
            .await
            .unwrap();
        let a = "aaaaaaa1111";
        let b = "bbbbbbb2222";
        store.update_pr_snapshot(&f.snap(a), min(1)).await.unwrap();
        // The same head read again is no new push.
        store.update_pr_snapshot(&f.snap(a), min(2)).await.unwrap();
        f.ci(task, a, CiState::Pending, min(2)).await;
        f.ci(task, a, CiState::Failing, min(6)).await;
        f.ci(task, a, CiState::Pending, min(8)).await;
        assert!(
            f.mark(
                task,
                ReviewMark::Request {
                    head: a.into(),
                    rounds: 1
                },
                min(9)
            )
            .await
        );
        // A new head ends the old head's running CI and its review round.
        store.update_pr_snapshot(&f.snap(b), min(12)).await.unwrap();
        f.ci(task, b, CiState::Pending, min(13)).await;
        f.ci(task, b, CiState::Passing, min(17)).await;
        assert!(
            f.mark(
                task,
                ReviewMark::Request {
                    head: b.into(),
                    rounds: 2
                },
                min(18)
            )
            .await
        );
        assert!(
            store
                .record_review(&ReviewWrite {
                    task,
                    number: 7,
                    review_state: ReviewState::Approved,
                    comment_cursor: 1,
                    review_cursor: 1,
                    rounds: Some(2),
                    next_counted: None,
                    recount: None,
                    repo: "o/r".into(),
                    codex_commits: vec!["bbbbbbb".into()],
                    codex_clean_commits: vec!["bbbbbbb".into()],
                    findings: Vec::new(),
                    settled: Vec::new(),
                    note: None,
                    now: min(25),
                })
                .await
                .unwrap()
        );
        assert_eq!(
            f.lane(task, Push).await,
            [
                s(Push, "push", 1, Some(1), "Pushed aaaaaaa to #7"),
                s(Push, "push", 12, Some(12), "Pushed bbbbbbb to #7"),
            ]
        );
        assert_eq!(
            f.lane(task, Ci).await,
            [
                s(Ci, "ci_episode", 2, Some(6), "CI failed"),
                s(Ci, "ci_episode", 8, Some(12), "Superseded by a push"),
                s(Ci, "ci_episode", 13, Some(17), "CI passed"),
            ]
        );
        assert_eq!(
            f.lane(task, Review).await,
            [
                s(Review, "round", 9, Some(12), "Superseded by a push"),
                s(
                    Review,
                    "round",
                    18,
                    Some(25),
                    "Review round 2 on bbbbbbb: reviewed"
                ),
            ]
        );
        let b_mark = |kind: &str, rounds: i64| {
            let head: String = b.into();
            match kind {
                "request" => ReviewMark::Request { head, rounds },
                "rerequest" => ReviewMark::Rerequest { head, rounds },
                "rerequested" => ReviewMark::Rerequested { head, rounds },
                _ => ReviewMark::Unrequest { head, rounds },
            }
        };
        // A replacement claim alone writes no round: it opens one only once posted.
        assert!(f.mark(task, b_mark("rerequest", 3), min(30)).await);
        assert_eq!(f.lane(task, Review).await.len(), 2);
        assert!(f.mark(task, b_mark("unrequest", 2), min(31)).await);
        // A request that was never posted ends its round.
        assert!(f.mark(task, b_mark("request", 3), min(40)).await);
        assert!(f.mark(task, b_mark("unrequest", 2), min(45)).await);
        let review = f.lane(task, Review).await;
        assert_eq!(
            review.last(),
            Some(&s(Review, "round", 40, Some(45), "Request not posted"))
        );
        // A replacement whose post failed leaves the unanswered round open, with no new one.
        assert!(f.mark(task, b_mark("request", 3), min(50)).await);
        assert!(f.mark(task, b_mark("rerequest", 3), min(55)).await);
        let review = f.lane(task, Review).await;
        assert_eq!(
            review.last(),
            Some(&s(Review, "round", 50, None, "Review round 3 on bbbbbbb"))
        );
        // A posted replacement with the same count is its own round.
        assert!(f.mark(task, b_mark("rerequested", 3), min(60)).await);
        let review = f.lane(task, Review).await;
        assert_eq!(
            review[review.len() - 2..],
            [
                s(Review, "round", 50, Some(60), "Replaced by a new request"),
                s(Review, "round", 60, None, "Review round 3 on bbbbbbb"),
            ]
        );
    }
);

store_matrix!(a_push_during_a_rerequest_opens_no_round, |store: Arc<
    dyn Store,
>| async move {
    use SpanLane::*;
    let f = fixture(&store).await;
    let task = f.task(false).await;
    f.delivery
        .link_pr(Caller::Human, task, "https://github.com/o/r/pull/7")
        .await
        .unwrap();
    let a = "aaaaaaa1111";
    store.update_pr_snapshot(&f.snap(a), min(1)).await.unwrap();
    let mark = |rerequested: bool, rounds: i64| {
        let head: String = a.into();
        if rerequested {
            ReviewMark::Rerequested { head, rounds }
        } else {
            ReviewMark::Request { head, rounds }
        }
    };
    assert!(f.mark(task, mark(false, 1), min(2)).await);
    assert!(
        f.mark(
            task,
            ReviewMark::Rerequest {
                head: a.into(),
                rounds: 2
            },
            min(5)
        )
        .await
    );
    // A new head lands while the replacement's post is in flight.
    store
        .update_pr_snapshot(&f.snap("bbbbbbb2222"), min(6))
        .await
        .unwrap();
    assert!(!f.mark(task, mark(true, 2), min(7)).await);
    assert_eq!(
        f.lane(task, Review).await,
        [s(Review, "round", 2, Some(6), "Superseded by a push")]
    );
});

store_matrix!(delegations_are_spans_of_their_task, |store: Arc<
    dyn Store,
>| async move {
    use SpanLane::*;
    let f = fixture(&store).await;
    let task = f.task(false).await;
    f.claim(task).await;
    let hints = [TaskHint::Full(task)];
    let dispatch = |call: &'static str, at: OffsetDateTime| DelegationDispatch {
        session: f.owner.session.id,
        agent: f.owner.agent.id,
        project: None,
        call_id: Some(call),
        description: "Build the thing",
        brief: "brief",
        model: None,
        subagent_type: None,
        isolation: None,
        task_hints: &hints,
        launch: Some(DelegationLaunch {
            harness_agent_id: Some(call),
            output_path: None,
            completed: false,
        }),
        now: at,
    };
    store
        .record_delegation(&dispatch("c1", min(1)))
        .await
        .unwrap();
    store
        .record_delegation(&dispatch("c2", min(2)))
        .await
        .unwrap();
    // Reported again: still one span.
    store
        .record_delegation(&dispatch("c1", min(3)))
        .await
        .unwrap();
    store
        .delegation_activity(&DelegationActivity {
            session: f.owner.session.id,
            harness_agent_id: "c1",
            agent_type: None,
            tool: None,
            start: false,
            reopen: false,
            finish: true,
            output_path: None,
            now: min(4),
        })
        .await
        .unwrap()
        .expect("known");
    assert_eq!(
        f.lane(task, Delegation).await,
        [
            s(Delegation, "subagent", 1, Some(4), "Build the thing"),
            s(Delegation, "subagent", 2, None, "Build the thing"),
        ]
    );
    // The task's end finishes the rest.
    f.clock.advance(Duration::minutes(9));
    f.service.cancel(Caller::Human, task).await.unwrap();
    let spans = f.lane(task, Delegation).await;
    assert!(spans.iter().all(|d| d.3.is_some()), "{spans:?}");
});

store_matrix!(pages_of_several_tasks_newest_first, |store: Arc<
    dyn Store,
>| async move {
    use SpanLane::*;
    let f = fixture(&store).await;
    let a = f.task(false).await;
    let b = f.task(false).await;
    let other = f.task(false).await;
    f.claim(a).await; // a: work from 0
    f.clock.advance(Duration::minutes(5));
    f.claim(b).await; // b: work from 5
    f.claim(other).await;
    f.clock.advance(Duration::minutes(5));
    f.block(a, WaitingOn::Human).await; // a: work ends at 10, owner mark at 10
    let page = |lanes: &'static [SpanLane], since, until, before, limit| {
        let store = store.clone();
        async move {
            store
                .task_spans_page(&SpanPage {
                    tasks: &[a, b],
                    lanes,
                    since,
                    until,
                    before,
                    limit,
                })
                .await
                .unwrap()
                .into_iter()
                .map(|s| (s.task_id, s.lane, s.kind, s.started_at))
                .collect::<Vec<_>>()
        }
    };
    let all = page(&[], None, None, None, 50).await;
    // Newest start first; `other`'s spans are not read.
    assert!(all.iter().all(|s| s.0 == a || s.0 == b), "{all:?}");
    let starts: Vec<_> = all.iter().map(|s| s.3).collect();
    let mut sorted = starts.clone();
    sorted.sort_by(|x, y| y.cmp(x));
    assert_eq!(starts, sorted);
    assert_eq!(all.last().unwrap(), &(a, Agent, "work".to_string(), min(0)));
    // Paging: the cursor is the last span's (started_at, id); pages never overlap.
    let full = store
        .task_spans_page(&SpanPage {
            tasks: &[a, b],
            lanes: &[],
            since: None,
            until: None,
            before: None,
            limit: 50,
        })
        .await
        .unwrap();
    let first = &full[..2];
    let rest = store
        .task_spans_page(&SpanPage {
            tasks: &[a, b],
            lanes: &[],
            since: None,
            until: None,
            before: Some((first[1].started_at, first[1].id)),
            limit: 50,
        })
        .await
        .unwrap();
    assert_eq!(rest, full[2..].to_vec());
    // Lanes.
    let agent = page(&[Agent], None, None, None, 50).await;
    assert!(!agent.is_empty() && agent.iter().all(|s| s.1 == Agent));
    // Window: spans live or ended at/after `since`, started at/before `until`.
    let early = page(&[Agent], None, Some(min(2)), None, 50).await;
    assert_eq!(early, vec![(a, Agent, "work".to_string(), min(0))]);
    let late = page(&[Agent], Some(min(11)), None, None, 50).await;
    assert_eq!(late, vec![(b, Agent, "work".to_string(), min(5))]);
    assert_eq!(page(&[], None, None, None, 1).await.len(), 1);
});
/// Every span of `task`, keyed by source, with its id: what a rerun must leave alone.
type Full = (
    uuid::Uuid,
    SpanLane,
    String,
    Option<String>,
    String,
    OffsetDateTime,
    Option<OffsetDateTime>,
);

async fn full(store: &Arc<dyn Store>, tasks: &[TaskId]) -> Vec<Full> {
    let mut out = Vec::new();
    for t in tasks {
        for s in store.task_spans(*t).await.unwrap() {
            out.push((
                s.id,
                s.lane,
                s.kind,
                s.source_ref,
                s.label,
                s.started_at,
                s.ended_at,
            ));
        }
    }
    out
}

/// `full` without ids: rebuilt spans get new ones.
fn shapes(spans: &[Full]) -> Vec<Full> {
    let mut out: Vec<Full> = spans
        .iter()
        .map(|s| {
            (
                uuid::Uuid::nil(),
                s.1,
                s.2.clone(),
                s.3.clone(),
                s.4.clone(),
                s.5,
                s.6,
            )
        })
        .collect();
    out.sort_by(|a, b| (a.5, &a.3).cmp(&(b.5, &b.3)));
    out
}

/// Runs the backfill one task per batch until it is done; returns the tasks it read.
async fn backfill(store: &Arc<dyn Store>) -> u64 {
    let mut tasks = 0;
    for _ in 0..20 {
        let b = store.backfill_task_spans(1, min(500)).await.unwrap();
        tasks += b.tasks;
        if b.done {
            return tasks;
        }
    }
    panic!("the backfill never finished");
}

store_matrix_raw!(
    backfill_rebuilds_history_once,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        let f = fixture(&store).await;
        // A planned task that shipped, with two delegations.
        let shipped = f.task(true).await;
        f.claim(shipped).await;
        f.clock.advance(Duration::minutes(5));
        let (_, plan) = f
            .service
            .propose_plan(&f.owner, shipped, "The plan".into(), None)
            .await
            .unwrap();
        f.clock.advance(Duration::minutes(25));
        f.service.approve_plan(shipped, plan.id).await.unwrap();
        let hints = [TaskHint::Full(shipped)];
        for (call, at) in [("c1", 31), ("c2", 32)] {
            store
                .record_delegation(&DelegationDispatch {
                    session: f.owner.session.id,
                    agent: f.owner.agent.id,
                    project: None,
                    call_id: Some(call),
                    description: "Build the thing",
                    brief: "brief",
                    model: None,
                    subagent_type: None,
                    isolation: None,
                    task_hints: &hints,
                    launch: Some(DelegationLaunch {
                        harness_agent_id: Some(call),
                        output_path: None,
                        completed: false,
                    }),
                    now: min(at),
                })
                .await
                .unwrap();
        }
        store
            .delegation_activity(&DelegationActivity {
                session: f.owner.session.id,
                harness_agent_id: "c1",
                agent_type: None,
                tool: None,
                start: false,
                reopen: false,
                finish: true,
                output_path: None,
                now: min(34),
            })
            .await
            .unwrap()
            .expect("known");
        f.delivery
            .link_pr(Caller::Human, shipped, "https://github.com/o/r/pull/7")
            .await
            .unwrap();
        f.clock.advance(Duration::minutes(10));
        f.service
            .complete(
                &f.owner,
                shipped,
                Completion {
                    summary: "done".into(),
                    ..Completion::default()
                },
            )
            .await
            .unwrap();
        store
            .advance_stage(&StageMove {
                task: shipped,
                to: DeliveryStage::Merged,
                implied: vec![],
                signal_id: None,
                detail: None,
                actor: Actor::Human,
                token: None,
                now: min(50),
                unblock: None,
            })
            .await
            .unwrap();
        // A task blocked on the owner, then on a vendor, and still being worked.
        let working = f.task(false).await;
        f.claim(working).await;
        f.clock.advance(Duration::minutes(10));
        f.block(working, WaitingOn::Human).await;
        f.clock.advance(Duration::minutes(10));
        f.claim(working).await;
        f.clock.advance(Duration::minutes(5));
        f.block(working, WaitingOn::External("vendor".into())).await;
        f.clock.advance(Duration::minutes(5));
        f.claim(working).await;
        // A task nobody touched has no spans.
        let idle = f.task(false).await;
        let tasks = [shipped, working, idle];

        let live = full(&store, &tasks).await;
        let lanes = |l: SpanLane| live.iter().filter(|s| s.1 == l).count();
        assert_eq!(
            [SpanLane::Delegation, SpanLane::Delivery, SpanLane::Owner].map(lanes),
            [2, 2, 3],
            "{live:?}"
        );
        assert!(live.iter().any(|s| s.1 == SpanLane::Agent && s.6.is_none()));
        // Beside the live writers' spans, the backfill writes nothing.
        assert_eq!(backfill(&store).await, 3);
        assert_eq!(full(&store, &tasks).await, live);
        let again = store.backfill_task_spans(1, min(600)).await.unwrap();
        assert_eq!((again.tasks, again.done), (0, true));

        // History from before the writers: the same spans, rebuilt.
        raw.execute("DELETE FROM task_spans").await;
        raw.execute("DELETE FROM rollup_state WHERE domain = 'task_spans'")
            .await;
        assert_eq!(backfill(&store).await, 3);
        let rebuilt = full(&store, &tasks).await;
        assert_eq!(shapes(&rebuilt), shapes(&live));

        // Run again from the start: every span is kept as it is.
        raw.execute("DELETE FROM rollup_state WHERE domain = 'task_spans'")
            .await;
        assert_eq!(backfill(&store).await, 3);
        assert_eq!(full(&store, &tasks).await, rebuilt);
    }
);

store_matrix_raw!(
    backfill_keeps_a_planning_parent_working_when_its_children_close,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        let f = fixture(&store).await;
        let parent = f.task(true).await;
        let child = f
            .service
            .create(
                Caller::Human,
                NewTask {
                    project_id: f.owner.project.as_ref().unwrap().id,
                    title: "child".into(),
                    parent_id: Some(parent),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap()
            .id;
        f.claim(parent).await;
        f.clock.advance(Duration::minutes(5));
        // The parent is planning: `children_complete` is recorded, its status stays.
        f.service.cancel(Caller::Human, child).await.unwrap();
        let events = store.task_events(parent).await.unwrap();
        assert!(
            events
                .iter()
                .any(|e| e.kind == axle::domain::TaskEventKind::ChildrenComplete)
        );
        let live = full(&store, &[parent]).await;
        raw.execute("DELETE FROM task_spans").await;
        backfill(&store).await;
        assert_eq!(shapes(&full(&store, &[parent]).await), shapes(&live));
        assert_eq!(
            f.lane(parent, SpanLane::Agent).await,
            [s(SpanLane::Agent, "work", 0, None, "Agent working")]
        );
    }
);

store_matrix_raw!(
    backfill_ends_a_legacy_claim_where_a_recorded_one_starts,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        use SpanLane::*;
        let f = fixture(&store).await;
        let task = f.task(true).await;
        // Claimed before the writers shipped: no span.
        f.claim(task).await;
        raw.execute("DELETE FROM task_spans").await;
        f.clock.advance(Duration::minutes(5));
        // The plan event, after: the writer opens work of its own.
        f.service
            .propose_plan(&f.owner, task, "The plan".into(), None)
            .await
            .unwrap();
        backfill(&store).await;
        // One stretch at a time: the replayed claim ends where the recorded work starts.
        assert_eq!(
            f.lane(task, Agent).await,
            [
                s(Agent, "work", 0, Some(5), "Agent working (end estimated)"),
                s(Agent, "work", 5, None, "Agent working"),
            ]
        );
    }
);

store_matrix_raw!(
    backfill_sees_a_delegation_end_committed_while_it_waits,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        use SpanLane::*;
        let f = fixture(&store).await;
        let task = f.task(false).await;
        f.claim(task).await;
        let hints = [TaskHint::Full(task)];
        store
            .record_delegation(&DelegationDispatch {
                session: f.owner.session.id,
                agent: f.owner.agent.id,
                project: None,
                call_id: Some("c1"),
                description: "Build the thing",
                brief: "brief",
                model: None,
                subagent_type: None,
                isolation: None,
                task_hints: &hints,
                launch: None,
                now: min(1),
            })
            .await
            .unwrap();
        let id = f.lane(task, Delegation).await;
        assert_eq!(id.len(), 1);
        let delegation = store
            .task_spans(task)
            .await
            .unwrap()
            .into_iter()
            .find(|s| s.lane == Delegation)
            .unwrap()
            .source_ref
            .unwrap();
        // A legacy delegation (no span) finishes while the backfill runs: its writer holds
        // the delegation's row until it commits.
        raw.execute("DELETE FROM task_spans").await;
        let finish = format!(
            "UPDATE delegations SET finished_at = '2026-11-01T12:09:00.000000Z' \
              WHERE id = '{delegation}'"
        );
        let finished = match &raw {
            common::RawDb::Sqlite(pool) => {
                let mut tx = pool.begin().await.unwrap();
                sqlx::query(sqlx::AssertSqlSafe(finish))
                    .execute(&mut *tx)
                    .await
                    .unwrap();
                let run = tokio::spawn({
                    let store = store.clone();
                    async move { backfill(&store).await }
                });
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                tx.commit().await.unwrap();
                run
            }
            #[cfg(feature = "pg-tests")]
            common::RawDb::Postgres(pool) => {
                let mut tx = pool.begin().await.unwrap();
                sqlx::query(sqlx::AssertSqlSafe(finish))
                    .execute(&mut *tx)
                    .await
                    .unwrap();
                let run = tokio::spawn({
                    let store = store.clone();
                    async move { backfill(&store).await }
                });
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                assert!(!run.is_finished(), "the backfill waits for the writer");
                tx.commit().await.unwrap();
                run
            }
        };
        finished.await.unwrap();
        assert_eq!(
            f.lane(task, Delegation).await,
            [s(Delegation, "subagent", 1, Some(9), "Build the thing")]
        );
    }
);
