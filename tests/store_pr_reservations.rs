//! Advisory file reservations from a PR's changed files (step 2): the guarded write, one event
//! per new head or set, notes only with the event, the clear, and liveness while the PR is
//! open whatever the task's lease.

#[macro_use]
mod common;

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::domain::{
    Actor, Address, DeliveryStage, Importance, Message, MessageId, MessageKind, PrState, Project,
    SessionId, Task, TaskEvent, TaskEventKind, TaskStatus,
};
use axle::service::delivery::DeliveryService;
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{Caller, Completion, NewTask, TaskService};
use axle::store::{
    PrPathsRecorded, PrPathsWrite, PrSnapshot, ReservationSource, Store, overlaps_with,
};
use serde_json::json;
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-11-29 9:00 UTC);
const KEY: &str = "github.com/acme/web";

struct Px {
    store: Arc<dyn Store>,
    clock: Arc<TestClock>,
    tasks: TaskService,
    delivery: DeliveryService,
    owner: Resolved,
    project: Project,
}

impl Px {
    async fn new(store: Arc<dyn Store>) -> Self {
        let clock = Arc::new(TestClock::new(T0));
        let tasks = TaskService::new(
            store.clone(),
            clock.clone(),
            Duration::minutes(15),
            Duration::hours(2),
            Duration::seconds(90),
        );
        let delivery = DeliveryService::new(store.clone(), clock.clone());
        let owner = IdentityService::resolve(
            &*store,
            &*clock,
            IdentityInput {
                project_key: Some(KEY.into()),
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
            .set_stages(&project, vec![DeliveryStage::InPr, DeliveryStage::Merged])
            .await
            .unwrap();
        Px {
            store,
            clock,
            tasks,
            delivery,
            owner,
            project,
        }
    }

    /// A claimed task with PR `n` linked and read at `sha`.
    async fn linked(&self, n: i64, sha: &str) -> Task {
        let t = self
            .tasks
            .create(
                Caller::Agent(&self.owner),
                NewTask {
                    project_id: self.project.id,
                    title: format!("task {n}"),
                    requires_plan: Some(false),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        self.tasks.claim(&self.owner, t.id).await.unwrap();
        self.delivery
            .link_pr(
                Caller::Human,
                t.id,
                &format!("https://github.com/acme/web/pull/{n}"),
            )
            .await
            .unwrap();
        self.read_at(n, sha, PrState::Open).await;
        t
    }

    async fn read_at(&self, n: i64, sha: &str, state: PrState) {
        self.store
            .update_pr_snapshot(
                &PrSnapshot {
                    repo: "acme/web".into(),
                    number: n,
                    state,
                    title: format!("Change {n}"),
                    head_ref: "feat/x".into(),
                    head_sha: sha.into(),
                    base_ref: "main".into(),
                    default_branch: Some("main".into()),
                    merged_at: None,
                    merge_commit_sha: None,
                    mergeable: None,
                },
                self.clock.now(),
            )
            .await
            .unwrap();
    }

    async fn record(
        &self,
        task: &Task,
        n: i64,
        sha: Option<&str>,
        paths: &[&str],
        notes: Vec<Message>,
    ) -> Option<PrPathsRecorded> {
        self.store
            .record_pr_paths(&PrPathsWrite {
                task: task.id,
                number: n,
                head_sha: sha.map(str::to_string),
                paths: paths.iter().map(|s| s.to_string()).collect(),
                truncated: false,
                skipped: 0,
                notes,
                now: self.clock.now(),
            })
            .await
            .unwrap()
    }

    /// `(task title, source, paths, pr)` of every live reservation.
    async fn live(&self) -> Vec<(String, ReservationSource, Vec<String>, Option<i64>)> {
        self.store
            .live_reservations(Some(self.project.id), self.clock.now())
            .await
            .unwrap()
            .into_iter()
            .map(|r| (r.task.title, r.source, r.paths, r.pr))
            .collect()
    }

    async fn pr_events(&self, task: &Task) -> Vec<TaskEvent> {
        self.store
            .task_events(task.id)
            .await
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == TaskEventKind::PrPaths)
            .collect()
    }

    fn note(&self, task: &Task) -> Message {
        Message {
            id: MessageId::new(),
            project_id: Some(self.project.id),
            from: Actor::Human,
            to: Address::Human,
            subject: Some("PRs overlap".into()),
            body: "both change a.rs".into(),
            importance: Importance::High,
            task_id: Some(task.id),
            reply_to: None,
            created_at: self.clock.now(),
            kind: MessageKind::System,
            options: Vec::new(),
        }
    }
}

fn strings(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

store_matrix!(pr_paths_are_recorded_once_per_head, |store: Arc<
    dyn Store,
>| async move {
    let px = Px::new(store).await;
    let t = px.linked(12, "aa1").await;
    let out = px
        .record(&t, 12, Some("aa1"), &["src/a.rs", "src/b.rs"], vec![])
        .await
        .expect("the PR is open at that head");
    assert!(out.changed);
    assert_eq!(out.paths, strings(&["src/a.rs", "src/b.rs"]));
    assert_eq!(
        px.live().await,
        vec![(
            "task 12".to_string(),
            ReservationSource::Pr,
            strings(&["src/a.rs", "src/b.rs"]),
            Some(12)
        )]
    );
    let events = px.pr_events(&t).await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].actor, Actor::Human);
    assert_eq!(
        events[0].payload,
        Some(
            json!({"number": 12, "head_sha": "aa1", "count": 2, "truncated": false,
                        "skipped": 0})
        )
    );
    assert_eq!(events[0].note.as_deref(), Some("PR #12 changes 2 files"));

    // The same head and files again (a re-read after a restart) writes nothing.
    let again = px
        .record(&t, 12, Some("aa1"), &["src/b.rs", "src/a.rs"], vec![])
        .await
        .unwrap();
    assert!(!again.changed);
    assert_eq!(px.pr_events(&t).await.len(), 1);

    // A new head: the old head's write is refused, the new one records an event even
    // with the same files, and a new set replaces the rows.
    px.read_at(12, "bb2", PrState::Open).await;
    assert!(
        px.record(&t, 12, Some("aa1"), &["x.rs"], vec![])
            .await
            .is_none()
    );
    let moved = px
        .record(&t, 12, Some("bb2"), &["src/a.rs", "src/b.rs"], vec![])
        .await
        .unwrap();
    assert!(moved.changed);
    px.clock.advance(Duration::seconds(1));
    let replaced = px
        .record(&t, 12, Some("bb2"), &["src/b.rs", "src/c.rs"], vec![])
        .await
        .unwrap();
    assert!(replaced.changed);
    assert_eq!(px.live().await[0].2, strings(&["src/b.rs", "src/c.rs"]));
    assert_eq!(px.pr_events(&t).await.len(), 3);
});

store_matrix!(
    the_write_is_refused_unless_the_pr_is_open_at_that_head,
    |store: Arc<dyn Store>| async move {
        let px = Px::new(store).await;
        let t = px.linked(12, "aa1").await;
        // Another PR number than the linked one.
        assert!(
            px.record(&t, 13, Some("aa1"), &["a.rs"], vec![])
                .await
                .is_none()
        );
        // A closed PR.
        px.read_at(12, "aa1", PrState::Closed).await;
        assert!(
            px.record(&t, 12, Some("aa1"), &["a.rs"], vec![])
                .await
                .is_none()
        );
        assert!(px.pr_events(&t).await.is_empty());
        assert!(px.live().await.is_empty());
    }
);

store_matrix!(notes_are_inserted_only_with_the_event, |store: Arc<
    dyn Store,
>| async move {
    let px = Px::new(store).await;
    let t = px.linked(12, "aa1").await;
    let first = px.note(&t);
    px.record(&t, 12, Some("aa1"), &["a.rs"], vec![first.clone()])
        .await
        .unwrap();
    let stored = px.store.get_message(first.id).await.unwrap().unwrap();
    assert_eq!(stored.to, Address::Human);
    assert_eq!(stored.importance, Importance::High);
    // Unchanged: the note offered again is not inserted.
    let second = px.note(&t);
    let out = px
        .record(&t, 12, Some("aa1"), &["a.rs"], vec![second.clone()])
        .await
        .unwrap();
    assert!(!out.changed);
    assert!(px.store.get_message(second.id).await.unwrap().is_none());
});

store_matrix!(
    clearing_ends_the_reservations_and_a_reopen_records_again,
    |store: Arc<dyn Store>| async move {
        let px = Px::new(store).await;
        let t = px.linked(12, "aa1").await;
        px.record(&t, 12, Some("aa1"), &["a.rs"], vec![])
            .await
            .unwrap();
        px.clock.advance(Duration::seconds(1));
        px.read_at(12, "aa1", PrState::Closed).await;
        let cleared = px.record(&t, 12, None, &[], vec![]).await.unwrap();
        assert!(cleared.changed);
        assert!(cleared.paths.is_empty());
        let events = px.pr_events(&t).await;
        assert_eq!(events.len(), 2);
        assert_eq!(events[1].payload.as_ref().unwrap()["head_sha"], json!(null));
        assert_eq!(
            events[1].note.as_deref(),
            Some("PR #12 is no longer open: its file reservations ended")
        );
        // Clearing again records nothing.
        assert!(!px.record(&t, 12, None, &[], vec![]).await.unwrap().changed);
        // Reopened at the same head: the files are recorded again.
        px.clock.advance(Duration::seconds(1));
        px.read_at(12, "aa1", PrState::Open).await;
        let back = px
            .record(&t, 12, Some("aa1"), &["a.rs"], vec![])
            .await
            .unwrap();
        assert!(back.changed);
        assert_eq!(px.live().await.len(), 1);
    }
);

store_matrix!(
    pr_reservations_are_live_while_the_pr_is_open,
    |store: Arc<dyn Store>| async move {
        let px = Px::new(store).await;
        let t = px.linked(12, "aa1").await;
        px.record(&t, 12, Some("aa1"), &["a.rs"], vec![])
            .await
            .unwrap();
        // Completed into `delivering`: no lease, no holder's claim, still live.
        let done = px
            .tasks
            .complete(
                &px.owner,
                t.id,
                Completion {
                    summary: "shipped".into(),
                    ..Completion::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(done.status, TaskStatus::Delivering);
        px.clock.advance(Duration::hours(5));
        assert_eq!(px.live().await.len(), 1);
        // A second task's declared paths overlap it, and the overlap names the PR.
        let u = px
            .tasks
            .create(
                Caller::Agent(&px.owner),
                NewTask {
                    project_id: px.project.id,
                    title: "other".into(),
                    requires_plan: Some(false),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        let live = px
            .store
            .live_reservations(Some(px.project.id), px.clock.now())
            .await
            .unwrap();
        let o = overlaps_with(u.id, px.project.id, &strings(&["**/*.rs"]), &live);
        assert_eq!(o.len(), 1);
        assert_eq!(o[0].task.id, t.id);
        assert_eq!(o[0].pr, Some(12));
        assert!(!o[0].declared);
        assert_eq!(o[0].sources(), vec!["pr"]);
        // Closed on GitHub: no longer live, even before the poller clears the rows.
        px.read_at(12, "aa1", PrState::Closed).await;
        assert!(px.live().await.is_empty());
        // Reopened, then the task is done: not live either.
        px.read_at(12, "aa1", PrState::Open).await;
        assert_eq!(px.live().await.len(), 1);
        px.delivery.mark_done(t.id).await.unwrap();
        assert!(px.live().await.is_empty());
    }
);

store_matrix!(
    an_unlink_or_relink_ends_the_old_prs_reservations,
    |store: Arc<dyn Store>| async move {
        let px = Px::new(store).await;
        let t = px.linked(12, "aa1").await;
        px.record(&t, 12, Some("aa1"), &["a.rs"], vec![])
            .await
            .unwrap();
        assert_eq!(px.live().await.len(), 1);

        // Relinked to PR 13: PR 12's files are gone, not shown as PR 13's.
        px.delivery
            .link_pr(Caller::Human, t.id, "https://github.com/acme/web/pull/13")
            .await
            .unwrap();
        px.read_at(13, "bb1", PrState::Open).await;
        assert!(px.live().await.is_empty(), "{:?}", px.live().await);
        // PR 13's own files are recorded as new.
        let out = px
            .record(&t, 13, Some("bb1"), &["b.rs"], vec![])
            .await
            .unwrap();
        assert!(out.changed);
        assert_eq!(
            px.live().await,
            vec![(
                "task 12".to_string(),
                ReservationSource::Pr,
                strings(&["b.rs"]),
                Some(13)
            )]
        );

        // Unlinked, then PR 14 linked: nothing of PR 13 survives either.
        px.delivery
            .unlink_pr(t.id, None, axle::domain::Actor::Human, None)
            .await
            .unwrap();
        px.delivery
            .link_pr(Caller::Human, t.id, "https://github.com/acme/web/pull/14")
            .await
            .unwrap();
        px.read_at(14, "cc1", PrState::Open).await;
        assert!(px.live().await.is_empty(), "{:?}", px.live().await);
    }
);
