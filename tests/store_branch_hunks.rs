//! Branch hunks (`store::branch_hunks`, fewer rebases step 1): one set per task and branch,
//! replaced by a newer head, kept against an older write, the hook's preferred over a PR's
//! at the same head; and the `/v1/push` service path that stores a push's hunks.

use crate::common;

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::delivery::hunks::{FileHunks, HunkSet};
use axle::domain::{Eligibility, SessionId, Task, TaskId};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{Caller, ClaimOutcome, NewTask, TaskService, WorkspaceInput};
use axle::store::{BranchHunksWrite, HunkSource, Store};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-12-17 9:00 UTC);
const SHA1: &str = "1111111111111111111111111111111111111111";
const SHA2: &str = "2222222222222222222222222222222222222222";

struct Env {
    store: Arc<dyn Store>,
    clock: Arc<TestClock>,
    svc: Arc<TaskService>,
}

impl Env {
    fn new(store: Arc<dyn Store>) -> Self {
        let clock = Arc::new(TestClock::new(T0));
        let svc = Arc::new(TaskService::new(
            store.clone(),
            clock.clone(),
            Duration::minutes(15),
            Duration::hours(2),
            Duration::seconds(90),
        ));
        Self { store, clock, svc }
    }

    async fn session(&self) -> Resolved {
        IdentityService::resolve(
            &*self.store,
            &*self.clock,
            IdentityInput {
                project_key: Some("github.com/acme/hunks".into()),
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

    async fn claimed(&self, by: &Resolved) -> Task {
        let t = self
            .svc
            .create(
                Caller::Agent(by),
                NewTask {
                    project_id: by.project.as_ref().unwrap().id,
                    title: "touch some lines".into(),
                    eligibility: Eligibility::default(),
                    requires_plan: Some(false),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        match self.svc.claim(by, t.id).await.unwrap() {
            ClaimOutcome::Claimed(t) => t,
            other => panic!("expected Claimed, got {other:?}"),
        }
    }
}

fn set(path: &str, ranges: &[[u32; 2]]) -> HunkSet {
    HunkSet {
        base: Some("b".repeat(40)),
        files: vec![FileHunks {
            path: path.into(),
            old_path: None,
            status: "modified".into(),
            ranges: ranges.to_vec(),
        }],
        truncated: false,
    }
}

async fn write(
    store: &dyn Store,
    task: TaskId,
    branch: &str,
    head: &str,
    source: HunkSource,
    s: &HunkSet,
    observed: OffsetDateTime,
) -> bool {
    store
        .record_branch_hunks(&BranchHunksWrite {
            task,
            branch,
            head,
            source,
            set: s,
            observed,
            now: observed,
        })
        .await
        .unwrap()
}

store_matrix!(
    a_newer_head_replaces_the_set,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store.clone());
        let me = env.session().await;
        let task = env.claimed(&me).await.id;
        assert!(store.task_branch_hunks(task).await.unwrap().is_empty());

        let first = set("src/a.rs", &[[3, 9]]);
        assert!(write(&*store, task, "feat/a", SHA1, HunkSource::Hook, &first, T0).await);
        let rows = store.task_branch_hunks(task).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            (
                rows[0].branch.as_str(),
                rows[0].head.as_str(),
                rows[0].source
            ),
            ("feat/a", SHA1, HunkSource::Hook)
        );
        assert_eq!(rows[0].set, first);
        assert_eq!(rows[0].observed_at, T0);

        // The same head from the same source, read earlier: refused.
        let before = T0 - Duration::seconds(1);
        assert!(
            !write(
                &*store,
                task,
                "feat/a",
                SHA1,
                HunkSource::Hook,
                &first,
                before
            )
            .await
        );

        // A newer head replaces the set whole.
        let second = set("src/b.rs", &[[1, 4]]);
        let t1 = T0 + Duration::minutes(5);
        assert!(write(&*store, task, "feat/a", SHA2, HunkSource::Hook, &second, t1).await);
        let rows = store.task_branch_hunks(task).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].head.as_str(), &rows[0].set), (SHA2, &second));

        // A later PR observation at a new head replaces old hook ranges. PR patch bases
        // are unknown, so this invalidates the stale set without making ranges comparable.
        let mut pr_set = set("src/c.rs", &[[2, 5]]);
        pr_set.base = None;
        let newer = T0 + Duration::minutes(10);
        assert!(
            write(
                &*store,
                task,
                "feat/a",
                "3333333333333333333333333333333333333333",
                HunkSource::Pr,
                &pr_set,
                newer,
            )
            .await
        );
        let rows = store.task_branch_hunks(task).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            (rows[0].head.as_str(), rows[0].source, &rows[0].set),
            (
                "3333333333333333333333333333333333333333",
                HunkSource::Pr,
                &pr_set,
            )
        );

        // A write observed before the stored one never moves the set back.
        assert!(!write(&*store, task, "feat/a", SHA1, HunkSource::Hook, &first, T0).await);
        assert_eq!(
            store.task_branch_hunks(task).await.unwrap()[0].head,
            "3333333333333333333333333333333333333333"
        );
    }
);

store_matrix!(the_hook_wins_over_a_pr_at_the_same_head, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store.clone());
    let me = env.session().await;
    let task = env.claimed(&me).await.id;
    let padded = set("src/a.rs", &[[1, 14]]);
    let widened = set("src/a.rs", &[[2, 30]]);
    // A PR's patches first; the hook's set for the same head replaces it.
    assert!(write(&*store, task, "feat/a", SHA1, HunkSource::Pr, &padded, T0).await);
    let t1 = T0 + Duration::seconds(30);
    assert!(
        write(
            &*store,
            task,
            "feat/a",
            SHA1,
            HunkSource::Hook,
            &widened,
            t1
        )
        .await
    );
    // A later PR read of the same head leaves the hook's set.
    let t2 = T0 + Duration::minutes(2);
    assert!(!write(&*store, task, "feat/a", SHA1, HunkSource::Pr, &padded, t2).await);
    let rows = store.task_branch_hunks(task).await.unwrap();
    assert_eq!((rows[0].source, &rows[0].set), (HunkSource::Hook, &widened));
    // A PR read of a newer head (a push from a machine without the hook) replaces it.
    assert!(write(&*store, task, "feat/a", SHA2, HunkSource::Pr, &padded, t2).await);
    let rows = store.task_branch_hunks(task).await.unwrap();
    assert_eq!(
        (rows[0].head.as_str(), rows[0].source),
        (SHA2, HunkSource::Pr)
    );
});

store_matrix!(
    a_late_hook_set_beats_an_earlier_read_pr_set,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store.clone());
        let me = env.session().await;
        let task = env.claimed(&me).await.id;
        let padded = set("src/a.rs", &[[1, 14]]);
        let widened = set("src/a.rs", &[[2, 30]]);
        // The hook read at T0, a webhook-driven PR read at T0 + 5 s was stored first, then the
        // hook's report arrives: same head, so the hook's set wins although it is older.
        let t1 = T0 + Duration::seconds(5);
        assert!(write(&*store, task, "feat/a", SHA1, HunkSource::Pr, &padded, t1).await);
        assert!(
            write(
                &*store,
                task,
                "feat/a",
                SHA1,
                HunkSource::Hook,
                &widened,
                T0
            )
            .await
        );
        let rows = store.task_branch_hunks(task).await.unwrap();
        assert_eq!((rows[0].source, &rows[0].set), (HunkSource::Hook, &widened));
        // The later read time stays: the server saw this head at T0 + 5 s.
        assert_eq!(rows[0].observed_at, t1);
        // So a delayed read of another head from before that is refused.
        let t_mid = T0 + Duration::seconds(3);
        assert!(
            !write(
                &*store,
                task,
                "feat/a",
                SHA2,
                HunkSource::Hook,
                &padded,
                t_mid
            )
            .await
        );
        let rows = store.task_branch_hunks(task).await.unwrap();
        assert_eq!(
            (rows[0].head.as_str(), rows[0].source),
            (SHA1, HunkSource::Hook)
        );
    }
);

store_matrix!(
    a_retargeted_pr_replaces_its_set_at_the_same_head,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store.clone());
        let me = env.session().await;
        let task = env.claimed(&me).await.id;
        let old_target = set("src/a.rs", &[[1, 14]]);
        let new_target = set("src/a.rs", &[[20, 40]]);
        // A PR read against its first target, then a newer read after a retarget: same head,
        // same source, so the newer set replaces it.
        assert!(
            write(
                &*store,
                task,
                "feat/a",
                SHA1,
                HunkSource::Pr,
                &old_target,
                T0
            )
            .await
        );
        let t1 = T0 + Duration::minutes(1);
        assert!(
            write(
                &*store,
                task,
                "feat/a",
                SHA1,
                HunkSource::Pr,
                &new_target,
                t1
            )
            .await
        );
        let rows = store.task_branch_hunks(task).await.unwrap();
        assert_eq!((&rows[0].set, rows[0].observed_at), (&new_target, t1));
        // An older PR read of the same head does not.
        assert!(
            !write(
                &*store,
                task,
                "feat/a",
                SHA1,
                HunkSource::Pr,
                &old_target,
                T0
            )
            .await
        );
        assert_eq!(
            store.task_branch_hunks(task).await.unwrap()[0].set,
            new_target
        );
        // Once the hook's set is stored, a later PR read at that head never replaces it.
        let hook = set("src/a.rs", &[[2, 30]]);
        let t2 = T0 + Duration::minutes(2);
        assert!(write(&*store, task, "feat/a", SHA1, HunkSource::Hook, &hook, t2).await);
        let t3 = T0 + Duration::minutes(3);
        assert!(
            !write(
                &*store,
                task,
                "feat/a",
                SHA1,
                HunkSource::Pr,
                &new_target,
                t3
            )
            .await
        );
        let rows = store.task_branch_hunks(task).await.unwrap();
        assert_eq!((rows[0].source, &rows[0].set), (HunkSource::Hook, &hook));
    }
);

store_matrix!(each_branch_and_task_keeps_its_own_set, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store.clone());
    let me = env.session().await;
    let task = env.claimed(&me).await.id;
    let other = env.claimed(&me).await.id;
    let a = set("src/a.rs", &[[1, 2]]);
    let b = set("src/b.rs", &[[5, 6]]);
    assert!(write(&*store, task, "feat/b", SHA2, HunkSource::Hook, &b, T0).await);
    assert!(write(&*store, task, "feat/a", SHA1, HunkSource::Hook, &a, T0).await);
    assert!(write(&*store, other, "feat/a", SHA2, HunkSource::Pr, &b, T0).await);
    let rows = store.task_branch_hunks(task).await.unwrap();
    let got: Vec<_> = rows
        .iter()
        .map(|r| (r.branch.as_str(), r.head.as_str(), &r.set))
        .collect();
    assert_eq!(got, vec![("feat/a", SHA1, &a), ("feat/b", SHA2, &b)]);
    let rows = store.task_branch_hunks(other).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!((rows[0].task, rows[0].source), (other, HunkSource::Pr));
    // A task that does not exist takes nothing.
    assert!(
        !write(
            &*store,
            TaskId::new(),
            "feat/a",
            SHA1,
            HunkSource::Hook,
            &a,
            T0
        )
        .await
    );
});

store_matrix!(
    a_push_report_stores_its_hunks_on_the_pushed_tasks,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store.clone());
        let me = env.session().await;
        let task = env.claimed(&me).await.id;
        env.svc
            .set_workspace(
                &me,
                task,
                &WorkspaceInput::new("/w/a", Some("feat/a")).unwrap(),
            )
            .await
            .unwrap();
        let tasks = env
            .svc
            .record_push(&me, "/w/a", "feat/a", SHA1, false, false, None, None)
            .await
            .unwrap();
        assert_eq!(tasks, vec![task]);
        // Uncapped input is capped: a bad range is dropped.
        let mut sent = set("src/a.rs", &[[3, 9], [0, 2]]);
        sent.files[0].ranges.push([20, 10]);
        // Observed 10 s before it was sent; the hook's clock runs a minute behind the server's.
        let observed = env.clock.now() - Duration::seconds(70);
        let sent_at = env.clock.now() - Duration::seconds(60);
        let took = env
            .svc
            .record_push_hunks(
                &tasks,
                "feat/a",
                &SHA1.to_uppercase(),
                sent,
                Some(observed),
                Some(sent_at),
            )
            .await
            .unwrap();
        assert_eq!(took, 1);
        let rows = store.task_branch_hunks(task).await.unwrap();
        assert_eq!(rows[0].head, SHA1, "stored lowercase like the push");
        assert_eq!(rows[0].set.files[0].ranges, vec![[3, 9]]);
        assert_eq!(rows[0].source, HunkSource::Hook);
        // Moved into the server's clock: 10 s before now.
        assert_eq!(rows[0].observed_at, env.clock.now() - Duration::seconds(10));
    }
);

store_matrix!(
    live_hunks_are_the_open_tasks_of_the_project,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store.clone());
        let me = env.session().await;
        let project = me.project.as_ref().unwrap().id;
        let a = env.claimed(&me).await.id;
        let b = env.claimed(&me).await.id;
        let gone = env.claimed(&me).await.id;
        let s = set("src/a.rs", &[[1, 2]]);
        for (t, branch) in [(a, "feat/a"), (b, "feat/b"), (gone, "feat/c")] {
            assert!(write(&*store, t, branch, SHA1, HunkSource::Hook, &s, T0).await);
        }
        env.svc.cancel(Caller::Agent(&me), gone).await.unwrap();
        let mut got: Vec<_> = store
            .live_branch_hunks(Some(project))
            .await
            .unwrap()
            .into_iter()
            .map(|(p, r)| (p, r.task))
            .collect();
        got.sort();
        let mut want = vec![(project, a), (project, b)];
        want.sort();
        assert_eq!(got, want, "the cancelled task's branch is left out");
        let all = store.live_branch_hunks(None).await.unwrap();
        assert_eq!(all.len(), 2);
        let other = axle::domain::ProjectId::new();
        assert!(
            store
                .live_branch_hunks(Some(other))
                .await
                .unwrap()
                .is_empty()
        );
    }
);

store_matrix!(
    same_code_pushes_post_one_note_in_each_thread,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store.clone());
        let me = env.session().await;
        let first = env.claimed(&me).await.id;
        env.clock.advance(Duration::seconds(5));
        let second = env.claimed(&me).await.id;
        let third = env.claimed(&me).await.id;
        let notes = |t: TaskId| {
            let store = store.clone();
            async move {
                store
                    .task_thread(t)
                    .await
                    .unwrap()
                    .into_iter()
                    .filter(|m| {
                        m.subject
                            .as_deref()
                            .is_some_and(|s| s.starts_with("Same code as task"))
                    })
                    .collect::<Vec<_>>()
            }
        };
        let push = |t: TaskId, branch: &'static str, s: HunkSet| {
            let svc = env.svc.clone();
            async move {
                svc.record_push_hunks(&[t], branch, SHA1, s, None, None)
                    .await
                    .unwrap()
            }
        };
        assert_eq!(
            push(first, "feat/first", set("src/a.rs", &[[10, 20]])).await,
            1
        );
        // Same file, different code: no note.
        assert_eq!(
            push(third, "feat/third", set("src/a.rs", &[[40, 50]])).await,
            1
        );
        assert!(notes(first).await.is_empty() && notes(third).await.is_empty());
        // Same region: one note in each thread, the second told to stack on the first.
        assert_eq!(
            push(second, "feat/second", set("src/a.rs", &[[15, 30]])).await,
            1
        );
        let (to_first, to_second) = (notes(first).await, notes(second).await);
        assert_eq!((to_first.len(), to_second.len()), (1, 1));
        assert!(
            to_first[0].body.contains("lines 15–20 of `src/a.rs`"),
            "{}",
            to_first[0].body
        );
        assert!(
            to_first[0].body.contains("You go first"),
            "{}",
            to_first[0].body
        );
        assert!(
            to_second[0]
                .body
                .contains("start your branch from `feat/first`"),
            "{}",
            to_second[0].body
        );
        assert!(notes(third).await.is_empty());
        // A newer push of the same code is not noted again.
        env.clock.advance(Duration::seconds(5));
        env.svc
            .record_push_hunks(
                &[second],
                "feat/second",
                SHA2,
                set("src/a.rs", &[[16, 30]]),
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            (notes(first).await.len(), notes(second).await.len()),
            (1, 1)
        );
    }
);

/// Links PR `number` of `acme/hunks` to `task` and records it as the forge shows it.
async fn pr(
    store: &dyn Store,
    task: TaskId,
    number: i64,
    head: &str,
    base: &str,
    state: axle::domain::PrState,
) {
    use axle::store::{LinkPrRequest, NewTaskPr, PrSnapshot};
    store
        .link_pr(&LinkPrRequest {
            task,
            pr: NewTaskPr {
                repo: "acme/hunks".into(),
                number: Some(number),
                url: format!("https://github.com/acme/hunks/pull/{number}"),
                linked_by: axle::domain::PrLinkedBy::Agent,
                project_id: None,
            },
            actor: axle::domain::Actor::Human,
            token: None,
            now: T0,
        })
        .await
        .unwrap();
    store
        .update_pr_snapshot(
            &PrSnapshot {
                repo: "acme/hunks".into(),
                number,
                state,
                title: "x".into(),
                head_ref: head.into(),
                head_sha: SHA1.into(),
                base_ref: base.into(),
                default_branch: Some("main".into()),
                merged_at: None,
                merge_commit_sha: None,
                mergeable: None,
                opened_at: None,
            },
            T0,
        )
        .await
        .unwrap();
}

store_matrix!(
    live_hunks_leave_out_merged_and_stacked_branches,
    |store: Arc<dyn Store>| async move {
        use axle::domain::PrState;
        let env = Env::new(store.clone());
        let me = env.session().await;
        let project = me.project.as_ref().unwrap().id;
        let parent = env.claimed(&me).await.id;
        let child = env.claimed(&me).await.id;
        let partner = env.claimed(&me).await.id;
        let s = set("src/a.rs", &[[1, 2]]);
        for (t, branch) in [
            (parent, "feat/parent"),
            (parent, "feat/old"),
            (child, "feat/child"),
            (partner, "feat/partner"),
        ] {
            assert!(write(&*store, t, branch, SHA1, HunkSource::Hook, &s, T0).await);
        }
        pr(&*store, parent, 1, "feat/parent", "main", PrState::Open).await;
        pr(&*store, parent, 2, "feat/old", "main", PrState::Merged).await;
        pr(&*store, partner, 5, "feat/partner", "main", PrState::Open).await;
        // Stacked on the parent's PR: its lines are against `feat/parent`.
        pr(
            &*store,
            child,
            3,
            "feat/child",
            "feat/parent",
            PrState::Open,
        )
        .await;
        let got = store.live_branch_hunks(Some(project)).await.unwrap();
        let live: Vec<_> = got
            .iter()
            .map(|(_, r)| (r.task, r.branch.clone()))
            .collect();
        assert_eq!(
            live,
            vec![
                (parent, "feat/parent".to_string()),
                (partner, "feat/partner".to_string()),
            ]
        );
        let pairs = axle::service::region_overlap::pairs(&got);
        assert!(pairs.iter().any(|p| (p.a, p.b) == (parent, partner)));
        assert!(
            pairs.iter().all(|p| (p.a, p.b) != (child, partner)),
            "the stacked child's inherited hunks must not create a child/partner pair"
        );
        // A branch whose closed PR was followed by an open one from it stays.
        pr(&*store, parent, 4, "feat/old", "main", PrState::Open).await;
        let got: Vec<_> = store
            .live_branch_hunks(Some(project))
            .await
            .unwrap()
            .into_iter()
            .map(|(_, r)| r.branch)
            .collect();
        assert_eq!(
            got,
            vec![
                "feat/old".to_string(),
                "feat/parent".to_string(),
                "feat/partner".to_string()
            ]
        );
    }
);

store_matrix!(
    a_note_once_is_inserted_once_under_concurrency,
    |store: Arc<dyn Store>| async move {
        use axle::domain::{Actor, Address, Importance, Message, MessageId, MessageKind};
        let env = Env::new(store.clone());
        let me = env.session().await;
        let task = env.claimed(&me).await;
        let note = |subject: &str| Message {
            id: MessageId::new(),
            project_id: Some(task.project_id),
            from: Actor::Human,
            to: Address::Task(task.id),
            subject: Some(subject.into()),
            body: "b".into(),
            importance: Importance::Normal,
            task_id: Some(task.id),
            reply_to: None,
            created_at: T0,
            kind: MessageKind::System,
            options: Vec::new(),
        };
        let tries: Vec<_> = (0..8)
            .map(|_| {
                let store = store.clone();
                let m = note("Same code as task x");
                tokio::spawn(async move { store.insert_message_once(&m).await.unwrap() })
            })
            .collect();
        let mut inserted = 0;
        for t in tries {
            inserted += usize::from(t.await.unwrap().is_some());
        }
        assert_eq!(inserted, 1);
        // Another subject is its own note.
        assert!(
            store
                .insert_message_once(&note("other"))
                .await
                .unwrap()
                .is_some()
        );
        let thread = store.task_thread(task.id).await.unwrap();
        let count = |s: &str| {
            thread
                .iter()
                .filter(|m| m.subject.as_deref() == Some(s))
                .count()
        };
        assert_eq!((count("Same code as task x"), count("other")), (1, 1));
    }
);

store_matrix!(
    concurrent_passes_post_one_note_in_each_thread,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store.clone());
        let me = env.session().await;
        let first = env.claimed(&me).await.id;
        let second = env.claimed(&me).await.id;
        let svc = env.svc.clone();
        let (one, two) = ([first], [second]);
        // Both branches pushed at once, each pass finding the other's hunks (or not yet).
        for head in [SHA1, SHA2] {
            let (a, b) = tokio::join!(
                svc.record_push_hunks(
                    &one,
                    "feat/first",
                    head,
                    set("src/a.rs", &[[10, 20]]),
                    None,
                    None
                ),
                svc.record_push_hunks(
                    &two,
                    "feat/second",
                    head,
                    set("src/a.rs", &[[15, 30]]),
                    None,
                    None
                ),
            );
            a.unwrap();
            b.unwrap();
        }
        for t in [first, second] {
            let notes = store
                .task_thread(t)
                .await
                .unwrap()
                .into_iter()
                .filter(|m| {
                    m.subject
                        .as_deref()
                        .is_some_and(|s| s.starts_with("Same code as task"))
                })
                .count();
            assert_eq!(notes, 1, "task {t}");
        }
    }
);
