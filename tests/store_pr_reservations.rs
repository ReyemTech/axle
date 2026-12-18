//! Advisory file reservations from a PR's changed files (step 2): the guarded write, one event
//! per new head or set, notes only with the event, the clear, and liveness while the PR is
//! open whatever the task's lease.

use crate::common;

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
        self.read_branch(n, sha, state, "feat/x", "main").await;
    }

    /// PR `n` read at `sha` in `state`, from branch `head` onto `base`.
    async fn read_branch(&self, n: i64, sha: &str, state: PrState, head: &str, base: &str) {
        self.store
            .update_pr_snapshot(
                &PrSnapshot {
                    repo: "acme/web".into(),
                    number: n,
                    state,
                    title: format!("Change {n}"),
                    head_ref: head.into(),
                    head_sha: sha.into(),
                    base_ref: base.into(),
                    default_branch: Some("main".into()),
                    merged_at: None,
                    merge_commit_sha: None,
                    mergeable: None,
                    opened_at: None,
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
                repo: "acme/web".into(),
                number: n,
                head_sha: sha.map(str::to_string),
                paths: paths.iter().map(|s| s.to_string()).collect(),
                truncated: false,
                skipped: 0,
                listed: false,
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

// A listed list after a stand-in at the same head records its event even with the same
// set (so the projector knows the full list was applied), and only once.
store_matrix!(
    a_listed_write_after_a_stand_in_is_recorded_once,
    |store: Arc<dyn Store>| async move {
        let px = Px::new(store).await;
        let t = px.linked(12, "aa1").await;
        let write = |listed: bool| PrPathsWrite {
            task: t.id,
            repo: "acme/web".into(),
            number: 12,
            head_sha: Some("aa1".into()),
            paths: strings(&["src/a.rs"]),
            truncated: false,
            skipped: 0,
            listed,
            notes: vec![],
            now: px.clock.now(),
        };
        let changed = |w: PrPathsWrite| {
            let store = px.store.clone();
            async move { store.record_pr_paths(&w).await.unwrap().unwrap().changed }
        };
        assert!(changed(write(false)).await);
        assert!(!changed(write(false)).await);
        assert!(changed(write(true)).await);
        assert!(!changed(write(true)).await);
        // A stand-in after the listed list, same set: nothing to record.
        assert!(!changed(write(false)).await);
        assert_eq!(px.pr_events(&t).await.len(), 2);
    }
);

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
            json!({"repo": "acme/web", "number": 12, "head_sha": "aa1", "count": 2, "truncated": false,
                        "skipped": 0, "listed": false})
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

store_matrix!(an_unlink_ends_only_that_prs_reservations, |store: Arc<
    dyn Store,
>| async move {
    let px = Px::new(store).await;
    let t = px.linked(12, "aa1").await;
    px.record(&t, 12, Some("aa1"), &["a.rs"], vec![])
        .await
        .unwrap();
    assert_eq!(px.live().await.len(), 1);

    // PR 13 joins the stack: PR 12, still open, keeps its files, named as its own.
    px.delivery
        .link_pr(Caller::Human, t.id, "https://github.com/acme/web/pull/13")
        .await
        .unwrap();
    px.read_at(13, "bb1", PrState::Open).await;
    assert_eq!(
        px.live().await,
        vec![(
            "task 12".to_string(),
            ReservationSource::Pr,
            strings(&["a.rs"]),
            Some(12)
        )]
    );
    // PR 13's own files are recorded as new, beside PR 12's.
    let out = px
        .record(&t, 13, Some("bb1"), &["b.rs"], vec![])
        .await
        .unwrap();
    assert!(out.changed);
    let live = px.live().await;
    assert_eq!(live.len(), 2, "{live:?}");
    assert_eq!(
        (live[0].2.clone(), live[0].3),
        (strings(&["a.rs"]), Some(12))
    );
    assert_eq!(
        (live[1].2.clone(), live[1].3),
        (strings(&["b.rs"]), Some(13))
    );

    // PR 12 unlinked: only its files go.
    px.delivery
        .unlink_pr(
            t.id,
            Some("https://github.com/acme/web/pull/12"),
            axle::domain::Actor::Human,
            None,
        )
        .await
        .unwrap();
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
});

store_matrix!(each_pr_of_a_stack_reserves_its_own_files, |store: Arc<
    dyn Store,
>| async move {
    let px = Px::new(store).await;
    // The top PR #3 (on `feat/a`) is linked before its parent #1 (on `main`): the stack is
    // #1 then #3 whatever the link order.
    let t = px.linked(3, "c3").await;
    px.read_branch(3, "c3", PrState::Open, "feat/b", "feat/a")
        .await;
    px.delivery
        .link_pr(Caller::Human, t.id, "https://github.com/acme/web/pull/1")
        .await
        .unwrap();
    px.read_branch(1, "c1", PrState::Open, "feat/a", "main")
        .await;
    let current = px.store.task_pr(t.id).await.unwrap().unwrap();
    assert_eq!(
        current.number,
        Some(3),
        "the current PR is the top of the stack"
    );

    // #3's files are named as #3's, not as the first-linked or bottom PR's.
    px.record(&t, 3, Some("c3"), &["src/b.rs", "src/shared.rs"], vec![])
        .await
        .expect("the current PR's write is taken");
    assert_eq!(
        px.live().await,
        vec![(
            "task 3".to_string(),
            ReservationSource::Pr,
            vec!["src/b.rs".to_string(), "src/shared.rs".to_string()],
            Some(3),
        )]
    );

    // The parent #1 reserves its own files too, the same glob included.
    px.record(&t, 1, Some("c1"), &["src/a.rs", "src/shared.rs"], vec![])
        .await
        .expect("an open PR of the stack reserves its files");
    assert_eq!(px.pr_events(&t).await.len(), 2, "one event per PR");
    // A write at a head the store has not read is refused.
    assert!(
        px.record(&t, 1, Some("old"), &["x"], vec![])
            .await
            .is_none()
    );
    let live = px.live().await;
    assert_eq!(live.len(), 2, "{live:?}");
    assert_eq!(
        (live[0].2.clone(), live[0].3),
        (
            vec!["src/a.rs".to_string(), "src/shared.rs".to_string()],
            Some(1)
        )
    );
    assert_eq!(live[1].3, Some(3));

    // #1 merges: only its own reservations end; #3 keeps every one of its files.
    px.read_branch(1, "c1", PrState::Merged, "feat/a", "main")
        .await;
    let cleared = px.record(&t, 1, None, &[], vec![]).await.unwrap();
    assert!(cleared.changed);
    assert_eq!(
        px.live().await,
        vec![(
            "task 3".to_string(),
            ReservationSource::Pr,
            vec!["src/b.rs".to_string(), "src/shared.rs".to_string()],
            Some(3),
        )]
    );
    // Recording #3 again at the same head changes nothing: its own last event counts.
    let again = px
        .record(&t, 3, Some("c3"), &["src/b.rs", "src/shared.rs"], vec![])
        .await
        .unwrap();
    assert!(!again.changed);

    // Unlinking #3 ends its reservations.
    px.delivery
        .unlink_pr(
            t.id,
            Some("https://github.com/acme/web/pull/3"),
            Actor::Human,
            None,
        )
        .await
        .unwrap();
    assert!(px.live().await.is_empty());
});

store_matrix!(
    an_overlap_with_two_prs_of_a_stack_notes_each_pr,
    |store: Arc<dyn Store>| async move {
        let px = Px::new(store).await;
        // Another task's stack: PR 12 changes `a.rs`, PR 13 changes `b.rs`.
        let other = px.linked(12, "c12").await;
        px.delivery
            .link_pr(
                Caller::Human,
                other.id,
                "https://github.com/acme/web/pull/13",
            )
            .await
            .unwrap();
        px.read_branch(13, "c13", PrState::Open, "feat/y", "feat/x")
            .await;
        px.record(&other, 12, Some("c12"), &["a.rs"], vec![])
            .await
            .unwrap();
        px.record(&other, 13, Some("c13"), &["b.rs"], vec![])
            .await
            .unwrap();

        // This task's PR 20 changes both files: one `pr_overlap` event per other PR, each
        // naming that PR by its own number (no message to the human).
        let mine = px.linked(20, "c20").await;
        let pr = px.store.task_pr(mine.id).await.unwrap().unwrap();
        let files = ["a.rs".to_string(), "b.rs".to_string()];
        assert!(
            px.delivery
                .apply_pr_files(&mine, &pr, "c20", &files, false, true)
                .await
                .unwrap()
        );
        let mut pairs: Vec<(i64, i64, String, serde_json::Value)> = px
            .store
            .task_events(mine.id)
            .await
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == TaskEventKind::PrOverlap)
            .map(|e| {
                let p = e.payload.unwrap();
                (
                    p["number"].as_i64().unwrap(),
                    p["other_number"].as_i64().unwrap(),
                    p["other_task"].as_str().unwrap().to_string(),
                    p["files"].clone(),
                )
            })
            .collect();
        pairs.sort_by_key(|p| p.1);
        let other_id = other.id.to_string();
        assert_eq!(
            pairs,
            vec![
                (20, 12, other_id.clone(), json!(["a.rs"])),
                (20, 13, other_id.clone(), json!(["b.rs"])),
            ]
        );
        assert!(
            !px.store
                .task_thread(mine.id)
                .await
                .unwrap()
                .iter()
                .any(|m| m
                    .subject
                    .as_deref()
                    .is_some_and(|s| s.contains("same files"))),
            "no message"
        );

        // PR 20 stops changing `b.rs`: only the pair with PR 13 stops.
        assert!(
            px.delivery
                .apply_pr_files(&mine, &pr, "c20", &["a.rs".to_string()], false, true)
                .await
                .unwrap()
        );
        let stops: Vec<i64> = px
            .store
            .task_events(mine.id)
            .await
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == TaskEventKind::PrOverlap)
            .filter_map(|e| {
                let p = e.payload?;
                (p["overlapping"] == json!(false)).then(|| p["other_number"].as_i64().unwrap())
            })
            .collect();
        assert_eq!(stops, [13]);
    }
);

// A PR linked from another project's repository reserves its files in that project: it
// overlaps the tasks there that change the same files, not the same-named files of its own
// task's project.
store_matrix!(
    a_cross_project_pr_reserves_in_its_repositorys_project,
    |store: Arc<dyn Store>| async move {
        let px = Px::new(store).await;
        let api = px
            .store
            .upsert_project("github.com/acme/api", "api", T0)
            .await
            .unwrap();
        let task_in = |project: axle::domain::ProjectId, title: &'static str| {
            let px = &px;
            async move {
                px.tasks
                    .create(
                        Caller::Human,
                        NewTask {
                            project_id: project,
                            title: title.into(),
                            requires_plan: Some(false),
                            ..NewTask::default()
                        },
                    )
                    .await
                    .unwrap()
            }
        };
        let read = |repo: &'static str, n: i64| {
            let px = &px;
            async move {
                px.store
                    .update_pr_snapshot(
                        &PrSnapshot {
                            repo: repo.into(),
                            number: n,
                            state: PrState::Open,
                            title: format!("Change {n}"),
                            head_ref: format!("feat/{n}"),
                            head_sha: format!("sha{n}"),
                            base_ref: "main".into(),
                            default_branch: Some("main".into()),
                            merged_at: None,
                            merge_commit_sha: None,
                            mergeable: None,
                            opened_at: None,
                        },
                        px.clock.now(),
                    )
                    .await
                    .unwrap();
            }
        };
        let link = |t: Task, url: &'static str| {
            let px = &px;
            async move {
                px.delivery.link_pr(Caller::Human, t.id, url).await.unwrap();
                t
            }
        };
        // `cross` is a web task with a PR in acme/api; `there` an api task; `home` a web task.
        let cross = link(
            task_in(px.project.id, "cross").await,
            "https://github.com/acme/api/pull/9",
        )
        .await;
        let there = link(
            task_in(api.id, "there").await,
            "https://github.com/acme/api/pull/10",
        )
        .await;
        let home = link(
            task_in(px.project.id, "home").await,
            "https://github.com/acme/web/pull/1",
        )
        .await;
        read("acme/api", 9).await;
        read("acme/api", 10).await;
        read("acme/web", 1).await;
        let files = strings(&["src/main.rs"]);
        for (t, n) in [(&there, 10), (&home, 1), (&cross, 9)] {
            let pr = px
                .store
                .task_prs(&[t.id])
                .await
                .unwrap()
                .into_iter()
                .find(|p| p.number == Some(n))
                .unwrap();
            assert!(
                px.delivery
                    .apply_pr_files(t, &pr, &format!("sha{n}"), &files, false, true)
                    .await
                    .unwrap()
            );
        }
        let live_in = |project: axle::domain::ProjectId| {
            let px = &px;
            async move {
                let mut v: Vec<(String, axle::domain::ProjectId)> = px
                    .store
                    .live_reservations(Some(project), px.clock.now())
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|r| (r.task.title, r.project_id))
                    .collect();
                v.sort();
                v
            }
        };
        assert_eq!(
            live_in(api.id).await,
            vec![("cross".into(), api.id), ("there".into(), api.id)]
        );
        assert_eq!(
            live_in(px.project.id).await,
            vec![("home".into(), px.project.id)]
        );
        // The overlap recorded on `cross` is with `there`'s PR, not with `home`'s.
        let overlaps: Vec<String> = px
            .store
            .task_events(cross.id)
            .await
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == TaskEventKind::PrOverlap)
            .map(|e| {
                e.payload.unwrap()["other_task"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect();
        assert_eq!(overlaps, vec![there.id.to_string()]);
        let live = px
            .store
            .live_reservations(None, px.clock.now())
            .await
            .unwrap();
        assert_eq!(
            overlaps_with(cross.id, api.id, &files, &live)
                .iter()
                .map(|o| o.task.id)
                .collect::<Vec<_>>(),
            vec![there.id]
        );
    }
);

store_matrix!(
    live_reservations_group_globs_per_task_source_and_pr,
    |store: Arc<dyn Store>| async move {
        use axle::store::{LiveReservation, PathsDeclaration};
        let px = Px::new(store).await;
        // One task with declared paths and two PRs of a stack, globs recorded out of order.
        let t = px.linked(3, "c3").await;
        px.read_branch(3, "c3", PrState::Open, "feat/b", "feat/a")
            .await;
        px.delivery
            .link_pr(Caller::Human, t.id, "https://github.com/acme/web/pull/1")
            .await
            .unwrap();
        px.read_branch(1, "c1", PrState::Open, "feat/a", "main")
            .await;
        px.record(&t, 3, Some("c3"), &["src/z.rs", "src/b.rs"], vec![])
            .await
            .unwrap();
        px.record(
            &t,
            1,
            Some("c1"),
            &["src/a.rs", "docs/a.md", "src/b.rs"],
            vec![],
        )
        .await
        .unwrap();
        let declared = strings(&["tests/**", "src/**"]);
        px.store
            .declare_paths(&PathsDeclaration {
                task: t.id,
                session: px.owner.session.id,
                actor: Actor::Agent(px.owner.agent.id, px.owner.session.id),
                paths: &declared,
                now: px.clock.now(),
                token: Some(px.owner.session.token_id),
            })
            .await
            .unwrap()
            .unwrap();
        // A second task, created later (a larger id), with one PR.
        let u = px.linked(5, "c5").await;
        px.record(&u, 5, Some("c5"), &["src/y.rs"], vec![])
            .await
            .unwrap();

        let t = px.store.get_task(t.id).await.unwrap().unwrap();
        let u = px.store.get_task(u.id).await.unwrap().unwrap();
        let entry = |task: &Task, source, pr, paths: &[&str]| LiveReservation {
            task: task.clone(),
            source,
            paths: strings(paths),
            pr,
            project_id: px.project.id,
        };
        let want = vec![
            entry(
                &t,
                ReservationSource::Declared,
                None,
                &["src/**", "tests/**"],
            ),
            entry(
                &t,
                ReservationSource::Pr,
                Some(1),
                &["docs/a.md", "src/a.rs", "src/b.rs"],
            ),
            entry(
                &t,
                ReservationSource::Pr,
                Some(3),
                &["src/b.rs", "src/z.rs"],
            ),
            entry(&u, ReservationSource::Pr, Some(5), &["src/y.rs"]),
        ];
        let now = px.clock.now();
        assert_eq!(px.store.live_reservations(None, now).await.unwrap(), want);
        assert_eq!(
            px.store
                .live_reservations(Some(px.project.id), now)
                .await
                .unwrap(),
            want
        );
    }
);
