//! PR stacks in the store: a task holds several PRs, read back in stack order; linking
//! appends, unlinking removes one, and the task's current PR is its last open one.

use std::sync::Arc;

use axle::clock::TestClock;
use axle::domain::{
    Actor, Address, CiState, DeliveryStage, Eligibility, Importance, MergeMethod, Message,
    MessageId, MessageKind, PlanState, PrLinkedBy, PrState, Priority, Project, ProjectDelivery,
    Task, TaskEvent, TaskEventKind, TaskId, TaskStatus,
};
use axle::service::tasks::{Caller, NewTask, TaskService};
use axle::store::{
    AdoptRequest, BranchSide, CiWrite, LinkOutcome, LinkPrRequest, NewTaskPr, PendingPrMerge,
    PrSnapshot, Store, UntrackedSeen,
};
use time::OffsetDateTime;
use time::macros::datetime;

const T0: OffsetDateTime = datetime!(2026-12-02 9:00 UTC);
const KEY: &str = "github.com/acme/web";
const REPO: &str = "acme/web";

struct Sx {
    store: Arc<dyn Store>,
    svc: TaskService,
    project: Project,
}

fn url(n: i64) -> String {
    format!("https://github.com/{REPO}/pull/{n}")
}

impl Sx {
    async fn new(store: Arc<dyn Store>) -> Self {
        let clock = Arc::new(TestClock::new(T0));
        let svc = TaskService::new(
            store.clone(),
            clock,
            time::Duration::minutes(15),
            time::Duration::hours(2),
            time::Duration::seconds(90),
        );
        let project = store.upsert_project(KEY, "web", T0).await.unwrap();
        Sx {
            store,
            svc,
            project,
        }
    }

    async fn task(&self, title: &str) -> Task {
        self.svc
            .create(
                Caller::Human,
                NewTask {
                    project_id: self.project.id,
                    title: title.into(),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap()
    }

    /// Delivery on (In PR, Merged) with the GitHub source reading `acme/web`.
    async fn github(&self) {
        let mut d = ProjectDelivery::defaults(&self.project, T0);
        d.stages = vec![DeliveryStage::InPr, DeliveryStage::Merged];
        d.repo = Some(REPO.into());
        d.github_enabled = true;
        self.store
            .set_project_delivery(&d, None, None)
            .await
            .unwrap();
    }

    /// Links PR `#n` to `task` at `T0 + minute` minutes.
    async fn link_at(&self, task: TaskId, n: i64, minute: i64) -> LinkOutcome {
        self.store
            .link_pr(&LinkPrRequest {
                task,
                pr: NewTaskPr {
                    repo: REPO.into(),
                    number: Some(n),
                    url: url(n),
                    linked_by: PrLinkedBy::Agent,
                    project_id: None,
                },
                actor: Actor::Human,
                token: None,
                now: T0 + time::Duration::minutes(minute),
            })
            .await
            .unwrap()
    }

    /// GitHub's view of PR `#n`: `head` onto `base`, in `state`.
    async fn snapshot(&self, n: i64, head: &str, base: &str, state: PrState) {
        self.store
            .update_pr_snapshot(
                &PrSnapshot {
                    repo: REPO.into(),
                    number: n,
                    state,
                    title: format!("PR {n}"),
                    head_ref: head.into(),
                    head_sha: format!("{head}-sha"),
                    base_ref: base.into(),
                    default_branch: Some("main".into()),
                    merged_at: (state == PrState::Merged).then_some(T0),
                    merge_commit_sha: None,
                    mergeable: None,
                    opened_at: None,
                },
                T0,
            )
            .await
            .unwrap()
            .expect("the PR is linked");
    }

    /// The task's PRs as `(number, position, of)`.
    async fn stack(&self, task: TaskId) -> Vec<(Option<i64>, u32, u32)> {
        self.store
            .task_prs(&[task])
            .await
            .unwrap()
            .into_iter()
            .map(|p| (p.number, p.position, p.of))
            .collect()
    }

    async fn current(&self, task: TaskId) -> Option<i64> {
        self.store
            .task_pr(task)
            .await
            .unwrap()
            .and_then(|p| p.number)
    }
}

store_matrix!(link_second_pr_appends, |store: Arc<dyn Store>| async move {
    let sx = Sx::new(store).await;
    let task = sx.task("ship").await;
    assert!(matches!(
        sx.link_at(task.id, 1, 0).await,
        LinkOutcome::Linked {
            position: 1,
            of: 1,
            ..
        }
    ));
    let LinkOutcome::Linked {
        task: t,
        position,
        of,
    } = sx.link_at(task.id, 2, 1).await
    else {
        panic!("expected Linked");
    };
    assert_eq!((position, of), (2, 2));
    assert_eq!(t.delivery_stage, Some(DeliveryStage::InPr));
    assert_eq!(
        sx.stack(task.id).await,
        vec![(Some(1), 1, 2), (Some(2), 2, 2)]
    );
    let prs = sx.store.task_prs(&[task.id]).await.unwrap();
    assert_eq!(prs[0].linked_at, T0);
    assert_eq!(prs[1].linked_at, T0 + time::Duration::minutes(1));
});

// `task_prs` reads only the listed tasks' PRs, once each, whatever the list repeats.
store_matrix!(
    task_prs_of_several_tasks,
    |store: Arc<dyn Store>| async move {
        let sx = Sx::new(store).await;
        let a = sx.task("a").await;
        let b = sx.task("b").await;
        let quiet = sx.task("no PR").await;
        let other = sx.task("not listed").await;
        sx.link_at(a.id, 1, 0).await;
        sx.link_at(b.id, 2, 1).await;
        sx.link_at(a.id, 3, 2).await;
        sx.link_at(other.id, 4, 3).await;
        let mut got: Vec<(TaskId, Option<i64>)> = sx
            .store
            .task_prs(&[b.id, a.id, quiet.id, a.id, TaskId::new()])
            .await
            .unwrap()
            .into_iter()
            .map(|p| (p.task_id, p.number))
            .collect();
        got.sort_by_key(|(_, n)| *n);
        assert_eq!(got, vec![(a.id, Some(1)), (b.id, Some(2)), (a.id, Some(3))]);
        assert!(sx.store.task_prs(&[]).await.unwrap().is_empty());
    }
);

store_matrix!(
    link_same_pr_is_unchanged,
    |store: Arc<dyn Store>| async move {
        let sx = Sx::new(store).await;
        let task = sx.task("ship").await;
        sx.link_at(task.id, 1, 0).await;
        sx.link_at(task.id, 2, 1).await;
        // The first PR again, though the task's current PR is the second.
        assert!(matches!(
            sx.link_at(task.id, 1, 2).await,
            LinkOutcome::Unchanged(_)
        ));
        assert_eq!(sx.stack(task.id).await.len(), 2);
    }
);

store_matrix!(
    pending_merge_finishes_once_for_the_same_request,
    |store: Arc<dyn Store>| async move {
        let sx = Sx::new(store).await;
        let task = sx.task("ship").await;
        sx.link_at(task.id, 1, 0).await;
        sx.link_at(task.id, 2, 1).await;
        let pending = PendingPrMerge {
            pr_url: url(1),
            uuid: "00000000-0000-4000-8000-000000000790".into(),
            head_sha: "original-head".into(),
            method: MergeMethod::Squash,
        };
        assert!(sx.store.pending_pr_merge_tasks().await.unwrap().is_empty());
        assert!(sx.store.start_pr_merge(task.id, &pending).await.unwrap());
        assert_eq!(sx.store.pending_pr_merge_tasks().await.unwrap(), [task.id]);
        let other = PendingPrMerge {
            pr_url: url(2),
            uuid: "00000000-0000-4000-8000-000000000791".into(),
            ..pending.clone()
        };
        assert!(!sx.store.start_pr_merge(task.id, &other).await.unwrap());
        assert_eq!(
            sx.store.pending_pr_merge(task.id).await.unwrap(),
            Some(pending.clone())
        );
        let event = TaskEvent {
            id: uuid::Uuid::now_v7(),
            task_id: task.id,
            at: T0,
            actor: Actor::Human,
            kind: TaskEventKind::MergeFailedFromUi,
            note: None,
            payload: None,
        };
        assert!(
            !sx.store
                .finish_pr_merge(&event, None, Some(&other.uuid))
                .await
                .unwrap()
        );
        assert!(
            sx.store
                .finish_pr_merge(&event, None, Some(&pending.uuid))
                .await
                .unwrap()
        );
        assert!(
            !sx.store
                .finish_pr_merge(&event, None, Some(&pending.uuid))
                .await
                .unwrap()
        );
        assert_eq!(sx.store.pending_pr_merge(task.id).await.unwrap(), None);
        assert!(sx.store.pending_pr_merge_tasks().await.unwrap().is_empty());
        assert_eq!(
            sx.store
                .task_events(task.id)
                .await
                .unwrap()
                .iter()
                .filter(|entry| entry.id == event.id)
                .count(),
            1
        );
    }
);

store_matrix!(
    link_pr_of_other_task_is_taken,
    |store: Arc<dyn Store>| async move {
        let sx = Sx::new(store).await;
        let (a, b) = (sx.task("a").await, sx.task("b").await);
        sx.link_at(a.id, 1, 0).await;
        sx.link_at(a.id, 2, 1).await;
        assert_eq!(sx.link_at(b.id, 1, 2).await, LinkOutcome::TakenBy(a.id));
        assert_eq!(sx.link_at(b.id, 2, 2).await, LinkOutcome::TakenBy(a.id));
        assert!(sx.stack(b.id).await.is_empty());
    }
);

store_matrix!(
    stack_order_follows_base_chain,
    |store: Arc<dyn Store>| async move {
        let sx = Sx::new(store).await;
        let task = sx.task("ship").await;
        // Linked out of order: #3, #1, #2.
        for (minute, n) in [3, 1, 2].into_iter().enumerate() {
            sx.link_at(task.id, n, minute as i64).await;
        }
        sx.snapshot(1, "a", "main", PrState::Open).await;
        sx.snapshot(2, "b", "a", PrState::Open).await;
        sx.snapshot(3, "c", "b", PrState::Open).await;
        assert_eq!(
            sx.stack(task.id).await,
            vec![(Some(1), 1, 3), (Some(2), 2, 3), (Some(3), 3, 3)]
        );
        // Each snapshot wrote its own row only.
        let heads: Vec<_> = sx
            .store
            .task_prs(&[task.id])
            .await
            .unwrap()
            .into_iter()
            .map(|p| p.head_ref)
            .collect();
        assert_eq!(
            heads,
            vec![Some("a".into()), Some("b".into()), Some("c".into())]
        );
        // Two tasks' stacks come back grouped, each in its own order.
        let other = sx.task("other").await;
        sx.link_at(other.id, 9, 9).await;
        let both = sx.store.task_prs(&[other.id, task.id]).await.unwrap();
        let mut tasks: Vec<_> = both.iter().map(|p| p.task_id).collect();
        tasks.dedup();
        assert_eq!(tasks.len(), 2);
    }
);

store_matrix!(task_pr_is_last_open_then_last_merged, |store: Arc<
    dyn Store,
>| async move {
    let sx = Sx::new(store).await;
    let task = sx.task("ship").await;
    sx.link_at(task.id, 1, 0).await;
    sx.link_at(task.id, 2, 1).await;
    sx.link_at(task.id, 3, 2).await;
    sx.snapshot(1, "a", "main", PrState::Merged).await;
    sx.snapshot(2, "b", "a", PrState::Open).await;
    sx.snapshot(3, "c", "b", PrState::Open).await;
    assert_eq!(sx.current(task.id).await, Some(3));
    sx.snapshot(3, "c", "b", PrState::Closed).await;
    assert_eq!(sx.current(task.id).await, Some(2));
    sx.snapshot(2, "b", "a", PrState::Merged).await;
    assert_eq!(sx.current(task.id).await, Some(2));
    // The closed PR sits last.
    assert_eq!(
        sx.stack(task.id).await,
        vec![(Some(1), 1, 3), (Some(2), 2, 3), (Some(3), 3, 3)]
    );
});

store_matrix!(
    unlink_one_pr_keeps_the_rest,
    |store: Arc<dyn Store>| async move {
        let sx = Sx::new(store).await;
        let task = sx.task("ship").await;
        sx.link_at(task.id, 1, 0).await;
        sx.link_at(task.id, 2, 1).await;
        // A PR the task does not hold removes nothing.
        assert!(
            sx.store
                .unlink_pr(task.id, &url(7), Actor::Human, None, T0)
                .await
                .unwrap()
                .is_none()
        );
        let removed = sx
            .store
            .unlink_pr(task.id, &url(1), Actor::Human, None, T0)
            .await
            .unwrap()
            .expect("removed");
        assert_eq!(removed.number, Some(1));
        assert_eq!(sx.stack(task.id).await, vec![(Some(2), 1, 1)]);
        let t = sx.store.get_task(task.id).await.unwrap().unwrap();
        assert_eq!(t.delivery_stage, Some(DeliveryStage::InPr));
        // The last PR clears the stage.
        sx.store
            .unlink_pr(task.id, &url(2), Actor::Human, None, T0)
            .await
            .unwrap()
            .expect("removed");
        let t = sx.store.get_task(task.id).await.unwrap().unwrap();
        assert_eq!(t.delivery_stage, None);
        assert!(sx.stack(task.id).await.is_empty());
    }
);

store_matrix!(
    fallback_links_when_pr_is_unlinked_even_if_task_has_one,
    |store: Arc<dyn Store>| async move {
        let sx = Sx::new(store).await;
        let task = sx.task("ship").await;
        sx.link_at(task.id, 1, 0).await;
        let outcome = sx
            .store
            .link_pr(&LinkPrRequest {
                task: task.id,
                pr: NewTaskPr {
                    repo: REPO.into(),
                    number: Some(2),
                    url: url(2),
                    linked_by: PrLinkedBy::BranchMatch,
                    project_id: None,
                },
                actor: Actor::Human,
                token: None,
                now: T0,
            })
            .await
            .unwrap();
        assert!(matches!(outcome, LinkOutcome::Linked { of: 2, .. }));
    }
);

store_matrix!(
    in_flight_has_one_row_per_pr,
    |store: Arc<dyn Store>| async move {
        let sx = Sx::new(store).await;
        sx.github().await;
        let task = sx.task("ship").await;
        sx.link_at(task.id, 1, 0).await;
        sx.link_at(task.id, 2, 1).await;
        sx.snapshot(1, "a", "main", PrState::Open).await;
        sx.snapshot(2, "b", "a", PrState::Open).await;
        let rows: Vec<_> = sx
            .store
            .delivery_in_flight()
            .await
            .unwrap()
            .into_iter()
            .map(|f| (f.task.id, f.pr.number, f.pr.position))
            .collect();
        assert_eq!(rows, vec![(task.id, Some(1), 1), (task.id, Some(2), 2)]);
    }
);

store_matrix!(
    claim_restack_wins_once_per_sha,
    |store: Arc<dyn Store>| async move {
        let sx = Sx::new(store).await;
        let task = sx.task("ship").await;
        sx.link_at(task.id, 1, 0).await;
        assert!(sx.store.claim_restack(&url(1), "p1").await.unwrap());
        assert!(!sx.store.claim_restack(&url(1), "p1").await.unwrap());
        assert!(sx.store.claim_restack(&url(1), "p2").await.unwrap());
        let pr = sx.store.task_pr(task.id).await.unwrap().unwrap();
        assert_eq!(pr.restack_sha.as_deref(), Some("p2"));
        // A PR no task holds is never claimed.
        assert!(!sx.store.claim_restack(&url(9), "p1").await.unwrap());
    }
);

store_matrix!(
    stack_parent_set_and_cleared,
    |store: Arc<dyn Store>| async move {
        let sx = Sx::new(store).await;
        let (parent, child) = (sx.task("parent").await, sx.task("child").await);
        sx.link_at(parent.id, 1, 0).await;
        sx.link_at(child.id, 2, 1).await;
        assert!(
            sx.store
                .set_pr_stack_parent(&url(2), parent.id, 1)
                .await
                .unwrap()
        );
        assert!(
            !sx.store
                .set_pr_stack_parent(&url(2), parent.id, 1)
                .await
                .unwrap()
        );
        let pr = sx.store.task_pr(child.id).await.unwrap().unwrap();
        assert_eq!(pr.stacked_on, Some((parent.id, 1)));
        assert!(sx.store.clear_pr_stack_parent(&url(2)).await.unwrap());
        assert!(!sx.store.clear_pr_stack_parent(&url(2)).await.unwrap());
        let pr = sx.store.task_pr(child.id).await.unwrap().unwrap();
        assert_eq!(pr.stacked_on, None);
    }
);

fn seen(sx: &Sx, n: i64, sha: &str, at: OffsetDateTime) -> UntrackedSeen {
    UntrackedSeen {
        project_id: sx.project.id,
        repo: REPO.into(),
        number: n,
        url: url(n),
        title: format!("Bump thing {n}"),
        author: "someone".into(),
        is_bot: false,
        head_ref: format!("feature-{n}"),
        base_ref: "main".into(),
        head_sha: sha.into(),
        trouble: vec!["ci_failing".into()],
        now: at,
    }
}

/// The rows `adopt_untracked_pr` inserts for an open, unclaimed task in `sx`'s project.
fn adopt_req(sx: &Sx, n: i64, at: OffsetDateTime) -> AdoptRequest {
    let task = Task {
        id: TaskId::new(),
        project_id: sx.project.id,
        parent_id: None,
        title: format!("Bump thing {n}"),
        body: String::new(),
        status: TaskStatus::Open,
        owner_session_id: None,
        owner_agent_id: None,
        lease_expires_at: None,
        lease_epoch: 0,
        lease_ttl: None,
        eligibility: Eligibility::default(),
        created_by: Actor::Human,
        created_at: at,
        updated_at: at,
        done_at: None,
        acked_at: None,
        version: 0,
        expected_prs: None,
        requires_plan: false,
        plan_state: PlanState::None,
        block: None,
        sanctioned: false,
        request_depth: 0,
        origin_task_id: None,
        request_chain: Vec::new(),
        request_dedupe_key: None,
        rank: None,
        plan_only: false,
        docs: Vec::new(),
        priority: Priority::Normal,
        size: axle::store::TaskSize::default(),
        requirements: axle::store::TaskRequirements::default(),
        delivery_stage: None,
    };
    let event = TaskEvent {
        id: uuid::Uuid::now_v7(),
        task_id: task.id,
        at,
        actor: Actor::Human,
        kind: TaskEventKind::Created,
        note: None,
        payload: None,
    };
    let first_message = Message {
        id: MessageId::new(),
        project_id: Some(sx.project.id),
        from: Actor::Human,
        to: Address::Task(task.id),
        subject: Some(task.title.clone()),
        body: String::new(),
        importance: Importance::Normal,
        task_id: Some(task.id),
        reply_to: None,
        created_at: at,
        kind: MessageKind::Message,
        options: Vec::new(),
    };
    AdoptRequest {
        repo: REPO.into(),
        number: n,
        task,
        event,
        first_message,
        token: None,
        now: at,
    }
}

store_matrix!(
    untracked_upsert_dismiss_adopt,
    |store: Arc<dyn Store>| async move {
        let sx = Sx::new(store).await;
        let t1 = T0 + time::Duration::minutes(1);
        let row = sx
            .store
            .upsert_untracked_pr(&seen(&sx, 5, "s1", T0))
            .await
            .unwrap()
            .expect("listed");
        assert_eq!((row.first_seen_at, row.last_seen_at), (T0, T0));
        assert_eq!(row.trouble, vec!["ci_failing".to_string()]);
        let again = sx
            .store
            .upsert_untracked_pr(&seen(&sx, 5, "s1", t1))
            .await
            .unwrap()
            .unwrap();
        assert_eq!((again.first_seen_at, again.last_seen_at), (T0, t1));
        assert_eq!(
            sx.store.untracked_prs(sx.project.id).await.unwrap().len(),
            1
        );

        // Dismissed: hidden until the head moves.
        assert!(sx.store.dismiss_untracked_pr(REPO, 5, t1).await.unwrap());
        assert!(!sx.store.dismiss_untracked_pr(REPO, 5, t1).await.unwrap());
        assert!(
            sx.store
                .untracked_prs(sx.project.id)
                .await
                .unwrap()
                .is_empty()
        );
        sx.store
            .upsert_untracked_pr(&seen(&sx, 5, "s1", t1))
            .await
            .unwrap();
        assert!(
            sx.store
                .untracked_prs(sx.project.id)
                .await
                .unwrap()
                .is_empty()
        );
        let moved = sx
            .store
            .upsert_untracked_pr(&seen(&sx, 5, "s2", t1))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(moved.dismissed_at, None);
        assert_eq!(
            sx.store.untracked_prs(sx.project.id).await.unwrap().len(),
            1
        );

        // Create task: an open, unclaimed task holding the PR, linked `adopted`.
        let req = adopt_req(&sx, 5, t1);
        let task = sx
            .store
            .adopt_untracked_pr(&req)
            .await
            .unwrap()
            .expect("adopted");
        assert_eq!(task.id, req.task.id);
        assert_eq!(task.status, TaskStatus::Open);
        assert_eq!(task.owner_session_id, None);
        assert_eq!(task.delivery_stage, Some(DeliveryStage::InPr));
        let pr = sx.store.task_pr(task.id).await.unwrap().unwrap();
        assert_eq!((pr.number, pr.linked_by), (Some(5), PrLinkedBy::Adopted));
        let kinds: Vec<_> = sx
            .store
            .task_events(task.id)
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.kind)
            .collect();
        assert!(kinds.contains(&TaskEventKind::PrLinked), "{kinds:?}");
        assert!(
            sx.store
                .untracked_prs(sx.project.id)
                .await
                .unwrap()
                .is_empty()
        );
        // A second adopt misses, and a held PR is not listed again.
        assert!(
            sx.store
                .adopt_untracked_pr(&adopt_req(&sx, 5, t1))
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            sx.store
                .upsert_untracked_pr(&seen(&sx, 5, "s3", t1))
                .await
                .unwrap()
                .is_none()
        );
        // An unknown PR is not adopted.
        assert!(
            sx.store
                .adopt_untracked_pr(&adopt_req(&sx, 6, t1))
                .await
                .unwrap()
                .is_none()
        );
    }
);

store_matrix!(ci_write_names_its_pr_when_heads_match, |store: Arc<
    dyn Store,
>| async move {
    let sx = Sx::new(store).await;
    let task = sx.task("ship").await;
    sx.link_at(task.id, 1, 0).await;
    sx.link_at(task.id, 2, 1).await;
    // One branch onto two bases: both PRs share a head SHA.
    sx.snapshot(1, "feat/a", "main", PrState::Open).await;
    sx.snapshot(2, "feat/a", "release", PrState::Open).await;
    let write = |number| CiWrite {
        task: task.id,
        repo: REPO.into(),
        number,
        head_sha: "feat/a-sha".into(),
        state: CiState::Passing,
        failing: vec![],
        note: None,
        now: T0,
    };
    let ci = || async {
        sx.store
            .task_prs(&[task.id])
            .await
            .unwrap()
            .into_iter()
            .map(|p| (p.number, p.ci_state))
            .collect::<Vec<_>>()
    };
    let w = sx.store.set_ci(&write(2)).await.unwrap().unwrap();
    assert!(w.changed);
    assert_eq!(
        ci().await,
        vec![(Some(1), CiState::None), (Some(2), CiState::Passing)]
    );
    sx.store.set_ci(&write(1)).await.unwrap().unwrap();
    assert_eq!(
        ci().await,
        vec![(Some(1), CiState::Passing), (Some(2), CiState::Passing)]
    );
    // A PR the task does not hold is refused.
    assert!(sx.store.set_ci(&write(3)).await.unwrap().is_none());
});

store_matrix!(
    snapshot_keeps_the_default_branch_and_prs_by_branch_finds_parents_and_children,
    |store: Arc<dyn Store>| async move {
        let sx = Sx::new(store).await;
        let parent = sx.task("parent").await;
        let child = sx.task("child").await;
        let other = sx.task("other").await;
        sx.link_at(parent.id, 1, 0).await;
        sx.link_at(child.id, 2, 1).await;
        sx.link_at(other.id, 3, 2).await;
        sx.snapshot(1, "feat/a", "main", PrState::Open).await;
        sx.snapshot(2, "feat/b", "feat/a", PrState::Merged).await;
        sx.snapshot(3, "feat/c", "main", PrState::Open).await;
        let pr = |rows: Vec<axle::domain::TaskPr>, n: i64| {
            rows.into_iter().find(|p| p.number == Some(n)).unwrap()
        };
        let row = pr(sx.store.task_prs(&[child.id]).await.unwrap(), 2);
        assert_eq!(row.default_branch.as_deref(), Some("main"));
        // A later snapshot without the repo keeps the stored default branch.
        sx.store
            .update_pr_snapshot(
                &PrSnapshot {
                    repo: REPO.into(),
                    number: 2,
                    state: PrState::Merged,
                    title: "PR 2".into(),
                    head_ref: "feat/b".into(),
                    head_sha: "feat/b-sha".into(),
                    base_ref: "feat/a".into(),
                    default_branch: None,
                    merged_at: Some(T0),
                    merge_commit_sha: None,
                    mergeable: None,
                    opened_at: None,
                },
                T0,
            )
            .await
            .unwrap();
        let row = pr(sx.store.task_prs(&[child.id]).await.unwrap(), 2);
        assert_eq!(row.default_branch.as_deref(), Some("main"));

        // The parent by its head `feat/a`, the child by its base `feat/a`, across tasks.
        let numbers = |rows: Vec<axle::domain::TaskPr>| {
            rows.into_iter()
                .filter_map(|p| p.number)
                .collect::<Vec<_>>()
        };
        let by = |branch: &'static str, side| {
            let store = sx.store.clone();
            async move { store.prs_by_branch(REPO, branch, side).await.unwrap() }
        };
        assert_eq!(numbers(by("feat/a", BranchSide::Head).await), vec![1]);
        assert_eq!(numbers(by("feat/a", BranchSide::Base).await), vec![2]);
        assert_eq!(numbers(by("main", BranchSide::Base).await), vec![1, 3]);
        assert!(by("main", BranchSide::Head).await.is_empty());
        assert!(
            sx.store
                .prs_by_branch("acme/other", "feat/a", BranchSide::Head)
                .await
                .unwrap()
                .is_empty()
        );
    }
);

store_matrix!(lineage_finds_every_parent_of_many_chains, |store: Arc<
    dyn Store,
>| async move {
    use axle::service::delivery::landing::{Landing, MAX_DEPTH, landing, lineage};
    let sx = Sx::new(store).await;
    // More independent chains than one chain's lookup budget (`MAX_DEPTH * 4`).
    let pairs = (MAX_DEPTH * 4 + 6) as i64;
    let mut children = Vec::new();
    for i in 0..pairs {
        let (p, c) = (1000 + 2 * i, 1001 + 2 * i);
        let parent = sx.task(&format!("parent {i}")).await;
        let child = sx.task(&format!("child {i}")).await;
        sx.link_at(parent.id, p, 0).await;
        sx.link_at(child.id, c, 0).await;
        let head = format!("feat/p{i}");
        sx.snapshot(p, &head, "main", PrState::Open).await;
        sx.snapshot(c, &format!("feat/c{i}"), &head, PrState::Merged)
            .await;
        children.push(sx.store.task_pr(child.id).await.unwrap().unwrap());
    }
    let known = lineage(&*sx.store, &children).await.unwrap();
    for (i, child) in children.iter().enumerate() {
        assert_eq!(
            landing(child, &known),
            Landing::Follows {
                parent: 1000 + 2 * i as i64,
                waiting_on: 1000 + 2 * i as i64
            },
            "child {i}"
        );
    }
});
