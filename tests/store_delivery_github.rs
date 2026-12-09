//! Store behaviour of the GitHub source, on both backends: what is in flight, fallback
//! candidates, PR snapshots, CI writes and notes, review cursors and source health.

#[macro_use]
mod common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::domain::{
    Actor, Address, CiState, DeliveryStage, FindingState, HealthState, Importance, Message,
    MessageId, MessageKind, PrState, Project, ProjectDelivery, ReviewState, SessionId, Severity,
    Task, TaskEventKind, TaskId,
};
use axle::service::delivery::DeliveryService;
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{Caller, Completion, NewTask, TaskService};
use axle::store::{
    CiWrite, NewFinding, PrSnapshot, ReviewMark, ReviewMarkWrite, ReviewWrite, Store,
};
use time::macros::datetime;

const T0: time::OffsetDateTime = datetime!(2026-11-28 10:00 UTC);
const T1: time::OffsetDateTime = datetime!(2026-11-28 10:02 UTC);
const T2: time::OffsetDateTime = datetime!(2026-11-28 10:05 UTC);

struct Gx {
    store: Arc<dyn Store>,
    tasks: TaskService,
    delivery: DeliveryService,
    owner: Resolved,
    project: Project,
}

impl Gx {
    async fn new(store: Arc<dyn Store>, key: &str) -> Self {
        let clock = Arc::new(TestClock::new(T0));
        let tasks = TaskService::new(
            store.clone(),
            clock.clone(),
            time::Duration::minutes(15),
            time::Duration::hours(2),
            time::Duration::seconds(90),
        );
        let delivery = DeliveryService::new(store.clone(), clock.clone());
        let owner = IdentityService::resolve(
            &*store,
            &*clock,
            IdentityInput {
                project_key: Some(key.into()),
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
        Gx {
            store,
            tasks,
            delivery,
            owner,
            project,
        }
    }

    async fn stages(&self, project: &Project, stages: &[DeliveryStage]) {
        self.delivery
            .set_stages(project, stages.to_vec())
            .await
            .unwrap();
    }

    async fn claimed_in(&self, project: &Project, title: &str) -> Task {
        let t = self
            .tasks
            .create(
                Caller::Human,
                NewTask {
                    project_id: project.id,
                    title: title.into(),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        if project.id == self.project.id {
            self.tasks.claim(&self.owner, t.id).await.unwrap();
        }
        t
    }

    async fn linked(&self, n: i64) -> Task {
        let t = self.claimed_in(&self.project, &format!("t{n}")).await;
        let repo = axle::delivery::links::repo_of_key(&self.project.key).unwrap();
        self.delivery
            .link_pr(
                Caller::Human,
                t.id,
                &format!("https://github.com/{repo}/pull/{n}"),
            )
            .await
            .unwrap()
    }

    fn snap(&self, n: i64, sha: &str) -> PrSnapshot {
        PrSnapshot {
            repo: "acme/web".into(),
            number: n,
            state: PrState::Open,
            title: "x".repeat(300),
            head_ref: "feat/a".into(),
            head_sha: sha.into(),
            base_ref: "main".into(),
            default_branch: Some("main".into()),
            merged_at: None,
            merge_commit_sha: None,
            mergeable: Some("clean".into()),
        }
    }

    fn note(&self, task: TaskId, body: &str) -> Message {
        Message {
            id: MessageId::new(),
            project_id: Some(self.project.id),
            from: Actor::Human,
            to: Address::Task(task),
            subject: Some("note".into()),
            body: body.into(),
            importance: Importance::High,
            task_id: Some(task),
            reply_to: None,
            created_at: T1,
            kind: MessageKind::System,
            options: Vec::new(),
        }
    }

    async fn system_notes(&self, task: TaskId) -> usize {
        self.store
            .task_thread(task)
            .await
            .unwrap()
            .iter()
            .filter(|m| m.kind == MessageKind::System)
            .count()
    }
}

store_matrix!(in_flight_selection, |store: Arc<dyn Store>| async move {
    let g = Gx::new(store.clone(), "github.com/acme/web").await;
    g.stages(&g.project, &[DeliveryStage::InPr, DeliveryStage::Merged])
        .await;
    let review = g.linked(1).await;
    let cancelled = g.linked(2).await;
    g.tasks.cancel(Caller::Human, cancelled.id).await.unwrap();
    let delivering = g.linked(3).await;
    g.tasks
        .complete(
            &g.owner,
            delivering.id,
            Completion {
                summary: "done".into(),
                ..Completion::default()
            },
        )
        .await
        .unwrap();
    let done = g.linked(4).await;
    g.tasks
        .complete(&g.owner, done.id, Completion::default())
        .await
        .unwrap();
    g.delivery.mark_done(done.id).await.unwrap();

    // A project without stages, and one with the GitHub source off.
    let off = store
        .upsert_project("github.com/acme/off", "off", T0)
        .await
        .unwrap();
    let plain = store
        .upsert_project("github.com/acme/plain", "plain", T0)
        .await
        .unwrap();
    let mut d = ProjectDelivery::defaults(&off, T0);
    d.stages = vec![DeliveryStage::InPr, DeliveryStage::Merged];
    d.github_enabled = false;
    store.set_project_delivery(&d, None, None).await.unwrap();
    for (p, n) in [(&off, 5), (&plain, 6)] {
        let t = g.claimed_in(p, "elsewhere").await;
        let repo = axle::delivery::links::repo_of_key(&p.key).unwrap();
        g.delivery
            .link_pr(
                Caller::Human,
                t.id,
                &format!("https://github.com/{repo}/pull/{n}"),
            )
            .await
            .unwrap();
    }

    let ids: Vec<TaskId> = store
        .delivery_in_flight()
        .await
        .unwrap()
        .iter()
        .map(|f| f.task.id)
        .collect();
    assert!(ids.contains(&review.id));
    assert!(ids.contains(&delivering.id));
    assert_eq!(ids.len(), 2, "{ids:?}");
    let f = store.delivery_in_flight().await.unwrap();
    assert!(f.iter().all(|f| f.pr.number.is_some()));
    assert!(f.iter().all(|f| f.waiting_since >= T0));
});

store_matrix!(
    fallback_candidates_shared_repo,
    |store: Arc<dyn Store>| async move {
        let g = Gx::new(store.clone(), "github.com/acme/mono/web").await;
        g.stages(&g.project, &[DeliveryStage::InPr, DeliveryStage::Merged])
            .await;
        let api = store
            .upsert_project("github.com/acme/mono/api", "api", T0)
            .await
            .unwrap();
        let web_task = g.claimed_in(&g.project, "web").await;
        g.claimed_in(&api, "api").await;
        let with_pr = g.claimed_in(&g.project, "has pr").await;
        g.delivery
            .link_pr(
                Caller::Human,
                with_pr.id,
                "https://github.com/acme/mono/pull/9",
            )
            .await
            .unwrap();
        let ids: Vec<TaskId> = store
            .fallback_candidates("acme/mono")
            .await
            .unwrap()
            .iter()
            .map(|t| t.id)
            .collect();
        // A task with PRs stays a candidate: a branch match adds to its stack.
        assert_eq!(ids, [web_task.id, with_pr.id]);
        assert!(
            store
                .fallback_candidates("acme/other")
                .await
                .unwrap()
                .is_empty()
        );
    }
);

store_matrix!(snapshot_updates_row, |store: Arc<dyn Store>| async move {
    let g = Gx::new(store.clone(), "github.com/acme/web").await;
    let t = g.linked(12).await;
    assert!(
        store
            .update_pr_snapshot(&g.snap(99, "aa1"), T1)
            .await
            .unwrap()
            .is_none(),
        "no task holds #99"
    );
    let previous = store
        .update_pr_snapshot(&g.snap(12, "aa1"), T1)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(previous.head_sha, None);
    let pr = store.task_pr(t.id).await.unwrap().unwrap();
    assert_eq!(pr.head_sha.as_deref(), Some("aa1"));
    assert_eq!(pr.title.as_ref().unwrap().chars().count(), 200);
    assert_eq!(pr.mergeable.as_deref(), Some("clean"));
    assert_eq!(pr.checked_at, Some(T1));

    // The list endpoint carries no mergeable word: the stored one is kept.
    let mut list = g.snap(12, "aa1");
    list.mergeable = None;
    store.update_pr_snapshot(&list, T2).await.unwrap();
    assert_eq!(
        store
            .task_pr(t.id)
            .await
            .unwrap()
            .unwrap()
            .mergeable
            .as_deref(),
        Some("clean")
    );

    // A new head starts with no CI word.
    store
        .set_ci(&CiWrite {
            task: t.id,
            repo: "acme/web".into(),
            number: 12,
            head_sha: "aa1".into(),
            state: CiState::Passing,
            failing: vec![],
            note: None,
            now: T2,
        })
        .await
        .unwrap();
    store
        .update_pr_snapshot(&g.snap(12, "bb2"), T2)
        .await
        .unwrap();
    assert_eq!(
        store.task_pr(t.id).await.unwrap().unwrap().ci_state,
        CiState::None
    );
});

store_matrix!(
    ci_event_only_on_word_change,
    |store: Arc<dyn Store>| async move {
        let g = Gx::new(store.clone(), "github.com/acme/web").await;
        let t = g.linked(12).await;
        store
            .update_pr_snapshot(&g.snap(12, "aa1"), T1)
            .await
            .unwrap();
        let write = |state, failing: Vec<&str>, sha: &str| CiWrite {
            task: t.id,
            repo: "acme/web".into(),
            number: 12,
            head_sha: sha.into(),
            state,
            failing: failing.into_iter().map(String::from).collect(),
            note: Some(g.note(t.id, "CI failing")),
            now: T1,
        };
        let ci_events = || async {
            store
                .task_events(t.id)
                .await
                .unwrap()
                .iter()
                .filter(|e| e.kind == TaskEventKind::CiChanged)
                .count()
        };
        // A stale head is refused.
        assert!(
            store
                .set_ci(&write(CiState::Pending, vec![], "zz9"))
                .await
                .unwrap()
                .is_none()
        );
        let w = store
            .set_ci(&write(CiState::Pending, vec![], "aa1"))
            .await
            .unwrap()
            .unwrap();
        assert!(w.changed && !w.noted);
        assert_eq!(ci_events().await, 1);
        let w = store
            .set_ci(&write(CiState::Pending, vec![], "aa1"))
            .await
            .unwrap()
            .unwrap();
        assert!(!w.changed);
        assert_eq!(ci_events().await, 1);

        let w = store
            .set_ci(&write(CiState::Failing, vec!["lint"], "aa1"))
            .await
            .unwrap()
            .unwrap();
        assert!(w.changed && w.noted);
        // The failing list changes, the word does not: no event, no note.
        let w = store
            .set_ci(&write(CiState::Failing, vec!["lint", "test"], "aa1"))
            .await
            .unwrap()
            .unwrap();
        assert!(!w.changed && !w.noted);
        assert_eq!(
            store.task_pr(t.id).await.unwrap().unwrap().ci_failing,
            ["lint", "test"]
        );
        store
            .set_ci(&write(CiState::Passing, vec![], "aa1"))
            .await
            .unwrap();
        let w = store
            .set_ci(&write(CiState::Failing, vec!["lint"], "aa1"))
            .await
            .unwrap()
            .unwrap();
        assert!(w.changed && !w.noted, "one note per head SHA");
        assert_eq!(ci_events().await, 4);
        assert_eq!(g.system_notes(t.id).await, 1);
        let last = store.task_events(t.id).await.unwrap();
        let last = last
            .iter()
            .rev()
            .find(|e| e.kind == TaskEventKind::CiChanged)
            .unwrap();
        let payload = last.payload.clone().unwrap();
        assert_eq!(payload["state"], "failing");
        assert_eq!(payload["head_sha"], "aa1");
        assert_eq!(payload["failing"], serde_json::json!(["lint"]));
    }
);

store_matrix!(ci_failing_since_spans_the_red_run, |store: Arc<
    dyn Store,
>| async move {
    let g = Gx::new(store.clone(), "github.com/acme/web").await;
    let t = g.linked(12).await;
    store
        .update_pr_snapshot(&g.snap(12, "aa1"), T0)
        .await
        .unwrap();
    let ci = |state, sha: &'static str, now| {
        let store = store.clone();
        async move {
            store
                .set_ci(&CiWrite {
                    task: t.id,
                    repo: "acme/web".into(),
                    number: 12,
                    head_sha: sha.into(),
                    state,
                    failing: vec!["lint".into()],
                    note: None,
                    now,
                })
                .await
                .unwrap()
                .unwrap();
            store.task_pr(t.id).await.unwrap().unwrap().ci_failing_since
        }
    };
    assert_eq!(ci(CiState::Pending, "aa1", T0).await, None);
    assert_eq!(ci(CiState::Failing, "aa1", T1).await, Some(T1), "went red");
    // A push that is still red keeps the start: the new head reads none, then pending,
    // then failing again.
    store
        .update_pr_snapshot(&g.snap(12, "bb2"), T2)
        .await
        .unwrap();
    let pr = store.task_pr(t.id).await.unwrap().unwrap();
    assert_eq!(
        (pr.ci_state, pr.ci_failing_since),
        (CiState::None, Some(T1))
    );
    assert_eq!(ci(CiState::Pending, "bb2", T2).await, Some(T1));
    let later = T2 + time::Duration::hours(1);
    assert_eq!(ci(CiState::Failing, "bb2", later).await, Some(T1));
    // Green clears it; red again starts a new run.
    assert_eq!(ci(CiState::Passing, "bb2", later).await, None);
    let again = later + time::Duration::minutes(5);
    assert_eq!(ci(CiState::Failing, "bb2", again).await, Some(again));
});

store_matrix!(closed_at_marks_when_the_pr_ended, |store: Arc<
    dyn Store,
>| async move {
    let g = Gx::new(store.clone(), "github.com/acme/web").await;
    let t = g.linked(12).await;
    let closed_at = || async { store.task_pr(t.id).await.unwrap().unwrap().closed_at };
    store
        .update_pr_snapshot(&g.snap(12, "aa1"), T0)
        .await
        .unwrap();
    assert_eq!(closed_at().await, None);
    let mut closed = g.snap(12, "aa1");
    closed.state = PrState::Closed;
    store.update_pr_snapshot(&closed, T1).await.unwrap();
    assert_eq!(closed_at().await, Some(T1), "first seen closed");
    store.update_pr_snapshot(&closed, T2).await.unwrap();
    assert_eq!(closed_at().await, Some(T1), "kept while closed");
    // Reopened, then merged: GitHub's merge time.
    store
        .update_pr_snapshot(&g.snap(12, "aa1"), T2)
        .await
        .unwrap();
    assert_eq!(closed_at().await, None, "a reopen clears it");
    let mut merged = g.snap(12, "aa1");
    merged.state = PrState::Merged;
    merged.merged_at = Some(T0);
    merged.merge_commit_sha = Some("mm1".into());
    store
        .update_pr_snapshot(&merged, T2 + time::Duration::minutes(1))
        .await
        .unwrap();
    assert_eq!(closed_at().await, Some(T0));
});

store_matrix!(
    review_cursors_move_forward,
    |store: Arc<dyn Store>| async move {
        let g = Gx::new(store.clone(), "github.com/acme/web").await;
        let t = g.linked(12).await;
        let write = |state, comments: i64, reviews: i64, note: bool| ReviewWrite {
            task: t.id,
            number: 12,
            review_state: state,
            comment_cursor: comments,
            review_cursor: reviews,
            rounds: None,
            repo: "acme/web".into(),
            codex_commits: vec![],
            findings: Vec::new(),
            settled: Vec::new(),
            note: note.then(|| g.note(t.id, "review")),
            now: T1,
        };
        assert!(
            store
                .record_review(&write(ReviewState::ChangesRequested, 5, 9, true))
                .await
                .unwrap()
        );
        assert!(
            !store
                .record_review(&write(ReviewState::ChangesRequested, 5, 9, true))
                .await
                .unwrap(),
            "the same reviews again write nothing"
        );
        assert!(
            !store
                .record_review(&ReviewWrite {
                    number: 13,
                    ..write(ReviewState::Approved, 6, 9, true)
                })
                .await
                .unwrap(),
            "another PR number"
        );
        assert!(
            store
                .record_review(&write(ReviewState::Approved, 3, 1, false))
                .await
                .unwrap()
        );
        let pr = store.task_pr(t.id).await.unwrap().unwrap();
        assert_eq!(pr.review_state, ReviewState::Approved);
        assert_eq!((pr.review_comment_cursor, pr.review_cursor), (5, 9));
        assert_eq!(g.system_notes(t.id).await, 1);
    }
);

fn finding(id: i64, severity: Severity) -> NewFinding {
    NewFinding {
        comment_id: id,
        severity,
        author: "chatgpt-codex-connector[bot]".into(),
        title: format!("finding {id} {}", "x".repeat(300)),
        path: Some("src/a.rs".into()),
        line: Some(id),
        url: Some(format!(
            "https://github.com/acme/web/pull/12#discussion_r{id}"
        )),
    }
}

store_matrix!(
    review_rounds_and_findings_move_forward_once,
    |store: Arc<dyn Store>| async move {
        let g = Gx::new(store.clone(), "github.com/acme/web").await;
        let t = g.linked(12).await;
        let write = |rounds: Option<i64>, findings: Vec<NewFinding>, settled| ReviewWrite {
            task: t.id,
            number: 12,
            review_state: ReviewState::None,
            comment_cursor: 0,
            review_cursor: 0,
            rounds,
            repo: "acme/web".into(),
            codex_commits: vec![],
            findings,
            settled,
            note: None,
            now: T1,
        };
        assert!(
            store
                .record_review(&write(Some(2), vec![finding(7, Severity::P1)], vec![]))
                .await
                .unwrap()
        );
        assert!(
            !store
                .record_review(&write(Some(2), vec![finding(7, Severity::P3)], vec![]))
                .await
                .unwrap(),
            "the same count and a finding already recorded write nothing"
        );
        assert!(
            !store
                .record_review(&write(Some(1), vec![], vec![]))
                .await
                .unwrap(),
            "the count never goes down"
        );
        assert!(
            !store
                .record_review(&ReviewWrite {
                    repo: "acme/other".into(),
                    ..write(Some(5), vec![finding(8, Severity::P2)], vec![])
                })
                .await
                .unwrap(),
            "another repo's PR 12"
        );
        assert!(
            store
                .record_review(&write(
                    None,
                    vec![finding(8, Severity::P3)],
                    vec![(7, FindingState::Answered)]
                ))
                .await
                .unwrap()
        );
        assert!(
            !store
                .record_review(&write(None, vec![], vec![(7, FindingState::Outdated)]))
                .await
                .unwrap(),
            "a settled finding stays settled"
        );
        assert!(
            store
                .record_review(&write(Some(3), vec![], vec![]))
                .await
                .unwrap()
        );
        let pr = store.task_pr(t.id).await.unwrap().unwrap();
        assert_eq!(pr.review_rounds, 3);
        let found = store.review_findings(t.id).await.unwrap();
        assert_eq!(
            found
                .iter()
                .map(|f| (f.comment_id, f.severity, f.state))
                .collect::<Vec<_>>(),
            [
                (7, Severity::P1, FindingState::Answered),
                (8, Severity::P3, FindingState::Open)
            ]
        );
        assert_eq!(found[0].title.chars().count(), 200, "titles are capped");
        assert_eq!((found[0].repo.as_str(), found[0].number), ("acme/web", 12));
        assert_eq!(found[0].line, Some(7));
        assert_eq!(found[0].updated_at, T1);
    }
);

store_matrix!(findings_and_rounds_follow_the_linked_pr, |store: Arc<
    dyn Store,
>| async move {
    let g = Gx::new(store.clone(), "github.com/acme/web").await;
    let t = g.linked(12).await;
    let quiet = g.linked(13).await;
    assert!(
        store
            .record_review(&ReviewWrite {
                task: t.id,
                number: 12,
                review_state: ReviewState::None,
                comment_cursor: 0,
                review_cursor: 0,
                rounds: Some(4),
                repo: "acme/web".into(),
                codex_commits: vec![],
                findings: vec![finding(7, Severity::P2)],
                settled: Vec::new(),
                note: None,
                now: T1,
            })
            .await
            .unwrap()
    );
    let listed = store.reviewed_open_prs().await.unwrap();
    assert_eq!(
        listed
            .iter()
            .map(|p| (p.task_id, p.review_rounds))
            .collect::<Vec<_>>(),
        [(t.id, 4)],
        "only PRs with review rounds"
    );
    assert!(store.reviewed_open_prs().await.unwrap()[0].task_id != quiet.id);
    assert_eq!(store.review_findings(t.id).await.unwrap().len(), 1);

    // A second PR starts from zero; the first keeps its rounds and findings (it is still
    // part of the task's stack).
    g.delivery
        .link_pr(Caller::Human, t.id, "https://github.com/acme/web/pull/14")
        .await
        .unwrap();
    assert_eq!(store.task_pr(t.id).await.unwrap().unwrap().review_rounds, 0);
    assert_eq!(store.review_findings(t.id).await.unwrap().len(), 1);
    assert_eq!(store.reviewed_open_prs().await.unwrap().len(), 1);
    // Unlinking the first PR drops its findings and rounds with it.
    store
        .unlink_pr(
            t.id,
            "https://github.com/acme/web/pull/12",
            axle::domain::Actor::Human,
            None,
            T1,
        )
        .await
        .unwrap()
        .expect("unlinked");
    assert!(store.review_findings(t.id).await.unwrap().is_empty());
    assert!(store.reviewed_open_prs().await.unwrap().is_empty());
});

store_matrix!(
    reviewed_open_prs_skip_closed_prs_and_finished_tasks,
    |store: Arc<dyn Store>| async move {
        let g = Gx::new(store.clone(), "github.com/acme/web").await;
        let rounds = |task: TaskId, n: i64| ReviewWrite {
            task,
            number: n,
            review_state: ReviewState::None,
            comment_cursor: 0,
            review_cursor: 0,
            rounds: Some(1),
            repo: "acme/web".into(),
            codex_commits: vec![],
            findings: Vec::new(),
            settled: Vec::new(),
            note: None,
            now: T1,
        };
        let open = g.linked(12).await;
        let closed = g.linked(13).await;
        assert!(store.record_review(&rounds(open.id, 12)).await.unwrap());
        assert!(store.record_review(&rounds(closed.id, 13)).await.unwrap());
        store
            .update_pr_snapshot(
                &PrSnapshot {
                    state: PrState::Closed,
                    ..g.snap(13, "aa1")
                },
                T2,
            )
            .await
            .unwrap();
        let listed: Vec<TaskId> = store
            .reviewed_open_prs()
            .await
            .unwrap()
            .iter()
            .map(|p| p.task_id)
            .collect();
        assert_eq!(listed, [open.id]);
        g.tasks.cancel(Caller::Human, open.id).await.unwrap();
        assert!(
            store.reviewed_open_prs().await.unwrap().is_empty(),
            "a cancelled task's PR is not listed"
        );
    }
);

store_matrix!(health_since_kept, |store: Arc<dyn Store>| async move {
    assert!(
        !store
            .set_github_health("token", HealthState::Ok, None, T0)
            .await
            .unwrap(),
        "a new scope starting ok is no change"
    );
    assert!(
        store
            .set_github_health("token", HealthState::Rejected, Some(T2), T1)
            .await
            .unwrap()
    );
    assert!(
        !store
            .set_github_health("token", HealthState::Rejected, None, T2)
            .await
            .unwrap()
    );
    let h = store.github_health().await.unwrap();
    assert_eq!(h.len(), 1);
    assert_eq!(h[0].state, HealthState::Rejected);
    assert_eq!(h[0].since, T1);
    assert_eq!(h[0].until, None);
    assert_eq!(h[0].last_ok_at, Some(T0));
    assert!(
        store
            .set_github_health("token", HealthState::Ok, None, T2)
            .await
            .unwrap()
    );
    let h = store.github_health().await.unwrap();
    assert_eq!((h[0].since, h[0].last_ok_at), (T2, Some(T2)));
});

store_matrix!(
    review_marks_are_guarded_writes,
    |store: Arc<dyn Store>| async move {
        let g = Gx::new(store.clone(), "github.com/acme/web").await;
        let t = g.linked(12).await;
        store
            .update_pr_snapshot(&g.snap(12, "aa11"), T1)
            .await
            .unwrap();
        let mark = |mark: ReviewMark, note: Option<Message>| ReviewMarkWrite {
            task: t.id,
            number: 12,
            mark,
            note,
        };
        let pr = || async { store.task_pr(t.id).await.unwrap().unwrap() };

        // Codex's reviewed commits fold in once each, a prefix and its full spelling as one.
        let write = |commits: &[&str]| ReviewWrite {
            task: t.id,
            number: 12,
            review_state: ReviewState::None,
            comment_cursor: 0,
            review_cursor: 0,
            rounds: Some(commits.len() as i64),
            repo: "acme/web".into(),
            codex_commits: commits.iter().map(|c| c.to_string()).collect(),
            findings: vec![],
            settled: vec![],
            note: None,
            now: T1,
        };
        assert!(store.record_review(&write(&["0ff1ce0"])).await.unwrap());
        assert!(
            store
                .record_review(&write(&["0ff1ce0123", "beef000"]))
                .await
                .unwrap()
        );
        assert!(!store.record_review(&write(&["0FF1CE0"])).await.unwrap());
        assert_eq!(
            pr().await.review_marks.codex_commits,
            ["0ff1ce0123", "beef000"]
        );

        // A request claims the head once; a head the PR is not at is never claimed.
        let request = |head: &str, rounds| ReviewMark::Request {
            head: head.into(),
            rounds,
        };
        assert!(
            !store
                .mark_review(&mark(request("bb22", 3), None))
                .await
                .unwrap()
        );
        assert!(
            store
                .mark_review(&mark(request("aa11", 3), None))
                .await
                .unwrap()
        );
        assert!(
            !store
                .mark_review(&mark(request("aa11", 3), None))
                .await
                .unwrap(),
            "a lost race posts nothing"
        );
        let now = pr().await;
        assert_eq!(now.review_marks.requested_head.as_deref(), Some("aa11"));
        assert_eq!(now.review_rounds, 3, "the pending request counts");
        // A failed post gives the claim back, with the count from before it.
        let back = ReviewMark::Unrequest {
            head: "aa11".into(),
            rounds: 2,
        };
        assert!(store.mark_review(&mark(back.clone(), None)).await.unwrap());
        assert!(!store.mark_review(&mark(back, None)).await.unwrap());
        let now = pr().await;
        assert_eq!(now.review_marks.requested_head, None);
        assert_eq!(now.review_rounds, 2);

        // No write token: one note per head.
        let wanted = || ReviewMark::Wanted {
            head: "aa11".into(),
        };
        let note = g.note(t.id, "post @codex review yourself");
        assert!(
            store
                .mark_review(&mark(wanted(), Some(note.clone())))
                .await
                .unwrap()
        );
        assert!(
            !store
                .mark_review(&mark(wanted(), Some(g.note(t.id, "again"))))
                .await
                .unwrap()
        );
        let thread = store.task_thread(t.id).await.unwrap();
        assert_eq!(
            thread
                .iter()
                .filter(|m| m.body.contains("yourself"))
                .count(),
            1
        );
        assert!(
            thread.iter().all(|m| m.body != "again"),
            "a lost guard posts no note"
        );

        // The cap note, once per PR.
        assert!(
            store
                .mark_review(&mark(ReviewMark::CapNoted, None))
                .await
                .unwrap()
        );
        assert!(
            !store
                .mark_review(&mark(ReviewMark::CapNoted, None))
                .await
                .unwrap()
        );
        // Reaching the cap is its own mark, once per PR.
        for done in [true, false] {
            assert_eq!(
                store
                    .mark_review(&mark(ReviewMark::CapReached, None))
                    .await
                    .unwrap(),
                done
            );
        }
        assert!(pr().await.review_marks.cap_reached);
        // A failed post gives it back, once.
        for (m, done) in [
            (ReviewMark::CapUnnoted, true),
            (ReviewMark::CapUnnoted, false),
            (ReviewMark::CapNoted, true),
        ] {
            assert_eq!(store.mark_review(&mark(m, None)).await.unwrap(), done);
        }

        // The patch hash: only for the current head, written when it changes.
        let diff = |head: &str, hash: &str| ReviewMark::Diff {
            head: head.into(),
            hash: hash.into(),
            heads: vec!["0ld1".into(), head.into()],
        };
        assert!(
            !store
                .mark_review(&mark(diff("bb22", "h1"), None))
                .await
                .unwrap()
        );
        assert!(
            store
                .mark_review(&mark(diff("aa11", "h1"), None))
                .await
                .unwrap()
        );
        assert!(
            !store
                .mark_review(&mark(diff("aa11", "h1"), None))
                .await
                .unwrap()
        );
        let now = pr().await;
        assert!(now.review_marks.cap_noted);
        assert_eq!(now.review_marks.wanted_head.as_deref(), Some("aa11"));
        assert_eq!(
            (
                now.review_marks.diff_head.as_deref(),
                now.review_marks.diff_hash.as_deref()
            ),
            (Some("aa11"), Some("h1"))
        );
        assert_eq!(now.review_marks.diff_heads, ["0ld1", "aa11"]);
        // Another task's PR of the same number is never touched.
        let other = g.linked(13).await;
        assert!(
            !store
                .mark_review(&ReviewMarkWrite {
                    task: other.id,
                    number: 12,
                    mark: ReviewMark::CapNoted,
                    note: None,
                })
                .await
                .unwrap()
        );
    }
);

store_matrix!(auto_merge_is_claimed_once_per_head, |store: Arc<
    dyn Store,
>| async move {
    let g = Gx::new(store.clone(), "github.com/acme/web").await;
    let t = g.linked(12).await;
    store
        .update_pr_snapshot(&g.snap(12, "aa11"), T1)
        .await
        .unwrap();
    // Never a head the PR is not at.
    assert!(!store.claim_auto_merge(t.id, 12, "bb22").await.unwrap());
    assert!(store.claim_auto_merge(t.id, 12, "aa11").await.unwrap());
    assert!(
        !store.claim_auto_merge(t.id, 12, "aa11").await.unwrap(),
        "one attempt per head: a lost race merges nothing"
    );
    // A push makes a new head, and a new attempt.
    store
        .update_pr_snapshot(&g.snap(12, "cc33"), T2)
        .await
        .unwrap();
    assert!(store.claim_auto_merge(t.id, 12, "cc33").await.unwrap());
    // Another task's PR of the same number is never touched.
    let other = g.linked(13).await;
    assert!(!store.claim_auto_merge(other.id, 12, "cc33").await.unwrap());

    // The blockers: written when they change, read back in order, cleared.
    let why = vec!["CI is failing.".to_string(), "GitHub: behind.".to_string()];
    assert!(
        store
            .set_auto_merge_blockers(t.id, 12, Some(&why))
            .await
            .unwrap()
    );
    assert!(
        !store
            .set_auto_merge_blockers(t.id, 12, Some(&why))
            .await
            .unwrap()
    );
    let rows = store.auto_merge_rows(t.id).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].number, Some(12));
    assert_eq!(rows[0].attempted_head.as_deref(), Some("cc33"));
    assert_eq!(rows[0].blockers.as_deref(), Some(&why[..]));
    assert!(store.set_auto_merge_blockers(t.id, 12, None).await.unwrap());
    assert_eq!(store.auto_merge_rows(t.id).await.unwrap()[0].blockers, None);
    assert!(
        store.auto_merge_rows(other.id).await.unwrap()[0]
            .blockers
            .is_none()
    );
});

store_matrix!(auto_merge_pause_marks_and_receipts, |store: Arc<
    dyn Store,
>| async move {
    use axle::store::{AutoMergeMark, AutoMergeReceipt};
    let g = Gx::new(store.clone(), "github.com/acme/web").await;
    let t = g.linked(12).await;
    store
        .update_pr_snapshot(&g.snap(12, "aa11"), T1)
        .await
        .unwrap();
    let row =
        |store: Arc<dyn Store>| async move { store.auto_merge_rows(t.id).await.unwrap().remove(0) };
    // Pause and resume: written only when they change.
    assert!(!row(store.clone()).await.paused);
    assert!(store.set_auto_merge_paused(t.id, 12, true).await.unwrap());
    assert!(!store.set_auto_merge_paused(t.id, 12, true).await.unwrap());
    assert!(row(store.clone()).await.paused);
    assert!(store.set_auto_merge_paused(t.id, 12, false).await.unwrap());
    assert!(!row(store.clone()).await.paused);
    assert!(!store.set_auto_merge_paused(t.id, 13, true).await.unwrap());

    // A branch update: once per head, never on a head the PR is not at.
    let update = AutoMergeMark::Update;
    assert!(
        !store
            .mark_auto_merge(t.id, 12, "bb22", &update)
            .await
            .unwrap()
    );
    assert!(
        store
            .mark_auto_merge(t.id, 12, "aa11", &update)
            .await
            .unwrap()
    );
    assert!(
        !store
            .mark_auto_merge(t.id, 12, "aa11", &update)
            .await
            .unwrap()
    );
    let failed = AutoMergeMark::UpdateFailed("conflict".into());
    assert!(
        store
            .mark_auto_merge(t.id, 12, "aa11", &failed)
            .await
            .unwrap()
    );
    assert!(
        !store
            .mark_auto_merge(t.id, 12, "aa11", &failed)
            .await
            .unwrap()
    );
    // Only for the head an update was asked on.
    assert!(
        !store
            .mark_auto_merge(t.id, 12, "bb22", &failed)
            .await
            .unwrap()
    );
    let r = row(store.clone()).await;
    assert_eq!(r.update_head.as_deref(), Some("aa11"));
    assert_eq!(r.update_error.as_deref(), Some("conflict"));

    // GitHub's auto-merge and the token refusal: once per head.
    assert!(
        store
            .mark_auto_merge(t.id, 12, "aa11", &AutoMergeMark::Native)
            .await
            .unwrap()
    );
    assert!(
        !store
            .mark_auto_merge(t.id, 12, "aa11", &AutoMergeMark::Native)
            .await
            .unwrap()
    );
    let refused = AutoMergeMark::NativeFailed("refused".into());
    assert!(
        store
            .mark_auto_merge(t.id, 12, "aa11", &refused)
            .await
            .unwrap()
    );
    assert!(
        !store
            .mark_auto_merge(t.id, 12, "bb22", &refused)
            .await
            .unwrap()
    );
    assert_eq!(
        row(store.clone()).await.native_error.as_deref(),
        Some("refused")
    );
    let denied = AutoMergeMark::Denied("403".into());
    assert!(
        store
            .mark_auto_merge(t.id, 12, "aa11", &denied)
            .await
            .unwrap()
    );
    assert!(
        !store
            .mark_auto_merge(t.id, 12, "aa11", &AutoMergeMark::Denied("again".into()))
            .await
            .unwrap()
    );
    let r = row(store.clone()).await;
    assert_eq!(r.native_head.as_deref(), Some("aa11"));
    assert_eq!(r.denied_head.as_deref(), Some("aa11"));
    assert_eq!(r.denied.as_deref(), Some("403"));

    // A new head: a new update, which clears the old error.
    store
        .update_pr_snapshot(&g.snap(12, "cc33"), T2)
        .await
        .unwrap();
    assert!(
        store
            .mark_auto_merge(t.id, 12, "cc33", &update)
            .await
            .unwrap()
    );
    let r = row(store.clone()).await;
    assert_eq!(r.update_head.as_deref(), Some("cc33"));
    assert_eq!(r.update_error, None);

    // The receipts: written when they change, read back, cleared.
    let receipts = vec![AutoMergeReceipt {
        source: "GitHub review".into(),
        reviewer: "coderabbitai".into(),
        sha: "cc33".into(),
        url: Some("https://github.com/acme/web/pull/12#pullrequestreview-1".into()),
    }];
    assert!(
        store
            .set_auto_merge_receipts(t.id, 12, Some(&receipts))
            .await
            .unwrap()
    );
    assert!(
        !store
            .set_auto_merge_receipts(t.id, 12, Some(&receipts))
            .await
            .unwrap()
    );
    assert_eq!(row(store.clone()).await.receipts, Some(receipts));
    assert!(store.set_auto_merge_receipts(t.id, 12, None).await.unwrap());
    assert_eq!(row(store.clone()).await.receipts, None);
});
