//! Related links between tasks (docs/superpowers/specs/2026-11-28-related-links-design.md),
//! on both backends.

use crate::common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::domain::{
    LinkKind, MessageKind, Priority, SessionId, Task, TaskEventKind, TaskId, TaskStatus, WaitingOn,
};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::messages::{BODY_LIMIT, SUBJECT_MAX};
use axle::service::tasks::{
    BlockInput, Caller, ClaimOutcome, Completion, FollowUp, FollowUpOutcome, MAX_LINKS, NewTask,
    TaskError, TaskService,
};
use axle::store::Store;
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-11-28 9:00 UTC);
const PROJECT: &str = "github.com/acme/platform-infra";

struct Env {
    store: Arc<dyn Store>,
    clock: Arc<TestClock>,
    svc: TaskService,
}

impl Env {
    fn new(store: Arc<dyn Store>) -> Self {
        let clock = Arc::new(TestClock::new(T0));
        let svc = TaskService::new(
            store.clone(),
            clock.clone(),
            Duration::minutes(15),
            Duration::hours(2),
            Duration::seconds(90),
        );
        Self { store, clock, svc }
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

    async fn task(&self, by: Caller<'_>, title: &str) -> Task {
        let project = match by {
            Caller::Agent(r) => r.project.as_ref().unwrap().id,
            Caller::Human => self.project().await,
        };
        self.clock.advance(Duration::seconds(1));
        self.svc
            .create(
                by,
                NewTask {
                    project_id: project,
                    title: title.into(),
                    body: "details".into(),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap()
    }

    async fn project(&self) -> axle::domain::ProjectId {
        self.store
            .get_project_by_key(PROJECT)
            .await
            .unwrap()
            .expect("a session created it")
            .id
    }

    async fn relate(
        &self,
        by: Caller<'_>,
        id: TaskId,
        add: &[(TaskId, LinkKind)],
        remove: &[TaskId],
    ) -> Result<Task, TaskError> {
        self.clock.advance(Duration::seconds(1));
        self.svc.relate(by, id, add, remove).await
    }

    async fn events(&self, t: &Task, kind: TaskEventKind) -> usize {
        self.store
            .task_events(t.id)
            .await
            .unwrap()
            .iter()
            .filter(|e| e.kind == kind)
            .count()
    }

    /// `(other task, label)` for each link of `t`.
    async fn links(&self, t: &Task) -> Vec<(TaskId, &'static str)> {
        self.svc
            .related(t.id)
            .await
            .unwrap()
            .iter()
            .map(|r| (r.other.id, r.label()))
            .collect()
    }
}

store_matrix!(
    links_read_from_both_sides,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let creator = env.session("mac").await;
        let a = env.task(Caller::Agent(&creator), "a").await;
        let b = env.task(Caller::Human, "b").await;
        let c = env.task(Caller::Human, "c").await;

        let t = env
            .relate(
                Caller::Agent(&creator),
                a.id,
                &[(b.id, LinkKind::Relates), (c.id, LinkKind::FollowUp)],
                &[],
            )
            .await
            .unwrap();
        assert!(t.version > a.version);
        assert_eq!(
            env.links(&a).await,
            vec![(b.id, "related to"), (c.id, "follow-up of")]
        );
        assert_eq!(env.links(&b).await, vec![(a.id, "related to")]);
        assert_eq!(env.links(&c).await, vec![(a.id, "follow-up")]);
        let related = env
            .store
            .task_events(a.id)
            .await
            .unwrap()
            .into_iter()
            .find(|e| e.kind == TaskEventKind::Related)
            .unwrap();
        let payload = related.payload.unwrap();
        assert_eq!(payload["added"][1]["kind"], "follow-up");
        assert_eq!(payload["added"][1]["id"], c.id.to_string());

        // The same link again changes nothing; a new kind replaces the pair's link.
        env.relate(
            Caller::Agent(&creator),
            a.id,
            &[(b.id, LinkKind::Relates)],
            &[],
        )
        .await
        .unwrap();
        assert_eq!(env.events(&a, TaskEventKind::Related).await, 1);
        env.relate(Caller::Human, b.id, &[(a.id, LinkKind::FollowUp)], &[])
            .await
            .unwrap();
        assert_eq!(env.links(&b).await, vec![(a.id, "follow-up of")]);
        assert_eq!(
            env.links(&a).await,
            vec![(c.id, "follow-up of"), (b.id, "follow-up")]
        );

        // Removal works from either side, whichever way the link points.
        env.relate(Caller::Agent(&creator), a.id, &[], &[b.id, c.id])
            .await
            .unwrap();
        assert!(env.links(&a).await.is_empty());
        assert!(env.links(&b).await.is_empty());
        assert_eq!(env.events(&a, TaskEventKind::Related).await, 2);
        // Removing a link that is not there is a no-op.
        env.relate(Caller::Human, a.id, &[], &[b.id]).await.unwrap();
        assert_eq!(env.events(&a, TaskEventKind::Related).await, 2);
    }
);

store_matrix!(bad_links_are_refused, |store: Arc<dyn Store>| async move {
    let env = Env::new(store);
    env.session("mac").await;
    let a = env.task(Caller::Human, "a").await;
    assert!(matches!(
        env.relate(Caller::Human, a.id, &[(a.id, LinkKind::Relates)], &[])
            .await,
        Err(TaskError::SelfLink)
    ));
    let ghost = TaskId::new();
    assert!(matches!(
        env.relate(Caller::Human, a.id, &[(ghost, LinkKind::Relates)], &[])
            .await,
        Err(TaskError::UnknownLinkTarget(t)) if t == ghost
    ));
    assert!(matches!(
        env.relate(Caller::Human, ghost, &[(a.id, LinkKind::Relates)], &[])
            .await,
        Err(TaskError::NotFound)
    ));

    // At most MAX_LINKS per task, counting links that point at it.
    let mut others = Vec::new();
    for i in 0..MAX_LINKS {
        others.push(env.task(Caller::Human, &format!("other {i}")).await);
    }
    let add: Vec<_> = others.iter().map(|t| (t.id, LinkKind::Relates)).collect();
    env.relate(Caller::Human, a.id, &add, &[]).await.unwrap();
    let extra = env.task(Caller::Human, "one too many").await;
    assert!(matches!(
        env.relate(Caller::Human, extra.id, &[(a.id, LinkKind::Relates)], &[])
            .await,
        Err(TaskError::TooManyLinks(t)) if t == a.id
    ));
    assert!(matches!(
        env.relate(Caller::Human, a.id, &[(extra.id, LinkKind::Relates)], &[])
            .await,
        Err(TaskError::TooManyLinks(t)) if t == a.id
    ));
    assert!(env.links(&extra).await.is_empty(), "nothing was written");
    assert_eq!(env.links(&a).await.len(), MAX_LINKS as usize);
    // Swapping one out in the same call fits.
    env.relate(
        Caller::Human,
        a.id,
        &[(extra.id, LinkKind::Relates)],
        &[others[0].id],
    )
    .await
    .unwrap();
    assert_eq!(env.links(&a).await.len(), MAX_LINKS as usize);
});

store_matrix!(only_the_creator_owner_or_human_links, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let creator = env.session("mac").await;
    let owner = env.session("linux").await;
    let stranger = env.session("pi").await;
    let a = env.task(Caller::Agent(&creator), "a").await;
    let b = env.task(Caller::Human, "b").await;
    let c = env.task(Caller::Human, "c").await;
    assert!(matches!(
        env.relate(
            Caller::Agent(&owner),
            a.id,
            &[(b.id, LinkKind::Relates)],
            &[]
        )
        .await,
        Err(TaskError::NotOwner)
    ));
    match env.svc.claim(&owner, a.id).await.unwrap() {
        ClaimOutcome::Claimed(_) => {}
        other => panic!("expected Claimed, got {other:?}"),
    }
    env.relate(
        Caller::Agent(&owner),
        a.id,
        &[(b.id, LinkKind::Relates)],
        &[],
    )
    .await
    .unwrap();
    env.relate(
        Caller::Agent(&creator),
        a.id,
        &[(c.id, LinkKind::Relates)],
        &[],
    )
    .await
    .unwrap();
    assert!(matches!(
        env.relate(Caller::Agent(&stranger), a.id, &[], &[b.id])
            .await,
        Err(TaskError::NotOwner)
    ));
    // Linking *to* a task needs no rights over it.
    env.relate(Caller::Human, b.id, &[(c.id, LinkKind::Relates)], &[])
        .await
        .unwrap();
    assert_eq!(env.links(&a).await.len(), 2);
});

store_matrix!(a_duplicate_is_cancelled_with_a_note, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let creator = env.session("mac").await;
    let original = env.task(Caller::Human, "the original").await;
    let dup = env.task(Caller::Agent(&creator), "the same again").await;

    let t = env
        .relate(
            Caller::Agent(&creator),
            dup.id,
            &[(original.id, LinkKind::Duplicate)],
            &[],
        )
        .await
        .unwrap();
    assert_eq!(t.status, TaskStatus::Cancelled);
    assert_eq!(env.links(&dup).await, vec![(original.id, "duplicate of")]);
    assert_eq!(env.links(&original).await, vec![(dup.id, "duplicated by")]);
    let cancelled = env
        .store
        .task_events(dup.id)
        .await
        .unwrap()
        .into_iter()
        .find(|e| e.kind == TaskEventKind::Cancelled)
        .unwrap();
    assert!(cancelled.note.unwrap().contains(&original.id.to_string()));
    let thread = env.store.task_thread(dup.id).await.unwrap();
    let note = thread.last().unwrap();
    assert_eq!(note.kind, MessageKind::System);
    assert!(
        note.body.contains("Duplicate of \"the original\""),
        "{}",
        note.body
    );
    assert_eq!(
        env.store
            .get_task(original.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        TaskStatus::Open,
        "the target is untouched"
    );

    // Two duplicate targets at once are refused.
    let other = env.task(Caller::Human, "other").await;
    let x = env.task(Caller::Human, "x").await;
    assert!(matches!(
        env.relate(
            Caller::Human,
            x.id,
            &[
                (original.id, LinkKind::Duplicate),
                (other.id, LinkKind::Duplicate)
            ],
            &[],
        )
        .await,
        Err(TaskError::DuplicateTwice)
    ));

    // A done task cannot be marked a duplicate (other links are fine).
    let worker = env.session("linux").await;
    let done = env.task(Caller::Agent(&creator), "finished").await;
    env.svc.claim(&worker, done.id).await.unwrap();
    env.svc
        .complete(
            &worker,
            done.id,
            Completion {
                summary: "done".into(),
                ..Completion::default()
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        env.relate(
            Caller::Agent(&creator),
            done.id,
            &[(original.id, LinkKind::Duplicate)],
            &[],
        )
        .await,
        Err(TaskError::DuplicateOfDone)
    ));
    assert!(env.links(&done).await.is_empty());
    let t = env
        .relate(
            Caller::Agent(&creator),
            done.id,
            &[(original.id, LinkKind::Relates)],
            &[],
        )
        .await
        .unwrap();
    assert_eq!(t.status, TaskStatus::Done);
});

store_matrix!(a_top_level_task_moves_under_a_parent, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let creator = env.session("mac").await;
    let lead = env.session("linux").await;
    let parent = env.task(Caller::Human, "parent").await;
    let loose = env.task(Caller::Agent(&creator), "loose").await;
    env.svc.claim(&lead, parent.id).await.unwrap();

    let moved = env
        .svc
        .move_under(Caller::Agent(&creator), loose.id, parent.id)
        .await
        .unwrap();
    assert_eq!(moved.parent_id, Some(parent.id));
    assert!(moved.version > loose.version);
    let event = env
        .store
        .task_events(loose.id)
        .await
        .unwrap()
        .into_iter()
        .find(|e| e.kind == TaskEventKind::MovedUnder)
        .unwrap();
    assert_eq!(event.note.as_deref(), Some("moved under \"parent\""));
    assert_eq!(event.payload.unwrap()["parent"], parent.id.to_string());
    // The parent counts it at once, and consolidates when it closes.
    let detail = env.svc.get(parent.id).await.unwrap();
    assert_eq!((detail.progress.done, detail.progress.total), (0, 1));
    env.svc.claim(&creator, loose.id).await.unwrap();
    env.svc
        .complete(
            &creator,
            loose.id,
            Completion {
                summary: "done".into(),
                ..Completion::default()
            },
        )
        .await
        .unwrap();
    let p = env.store.get_task(parent.id).await.unwrap().unwrap();
    assert_eq!(
        p.status,
        TaskStatus::Review,
        "last child closed: parent to review"
    );

    // Refusals.
    let other = env.task(Caller::Human, "other").await;
    assert!(matches!(
        env.svc.move_under(Caller::Human, other.id, other.id).await,
        Err(TaskError::OwnParent)
    ));
    assert!(matches!(
        env.svc
            .move_under(Caller::Human, other.id, TaskId::new())
            .await,
        Err(TaskError::UnknownParent)
    ));
    assert!(matches!(
        env.svc.move_under(Caller::Human, loose.id, other.id).await,
        Err(TaskError::AlreadyAChild)
    ));
    // `parent` is now an ancestor of `loose`: moving it under `loose` would be a cycle
    // (refused for a done parent first, so use an open grandchild).
    let grandparent = env.task(Caller::Human, "top").await;
    let child = env
        .svc
        .create(
            Caller::Human,
            NewTask {
                project_id: grandparent.project_id,
                parent_id: Some(grandparent.id),
                title: "child".into(),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        env.svc
            .move_under(Caller::Human, grandparent.id, child.id)
            .await,
        Err(TaskError::ParentIsDescendant)
    ));
    let cancelled = env.task(Caller::Human, "gone").await;
    env.svc.cancel(Caller::Human, cancelled.id).await.unwrap();
    assert!(matches!(
        env.svc
            .move_under(Caller::Human, other.id, cancelled.id)
            .await,
        Err(TaskError::ParentClosed(TaskStatus::Cancelled))
    ));
    assert!(matches!(
        env.svc.move_under(Caller::Human, other.id, loose.id).await,
        Err(TaskError::ParentClosed(TaskStatus::Done))
    ));
    // Only its creator, its owner or the human may move it.
    let mine = env.task(Caller::Agent(&creator), "mine").await;
    assert!(matches!(
        env.svc
            .move_under(Caller::Agent(&lead), mine.id, other.id)
            .await,
        Err(TaskError::NotOwner)
    ));
    env.svc.claim(&lead, mine.id).await.unwrap();
    env.svc
        .move_under(Caller::Agent(&lead), mine.id, other.id)
        .await
        .unwrap();
    // A task in another project, unless the parent spans it.
    let elsewhere = IdentityService::resolve(
        &*env.store,
        &*env.clock,
        IdentityInput {
            project_key: Some("github.com/acme/web-app".into()),
            folder: None,
            host: "mac".into(),
            harness: "claude-code".into(),
            session: SessionId::new(),
            token: common::token(&*env.store).await,
        },
    )
    .await
    .unwrap();
    let foreign = env.task(Caller::Agent(&elsewhere), "web part").await;
    assert!(matches!(
        env.svc
            .move_under(Caller::Human, foreign.id, other.id)
            .await,
        Err(TaskError::ChildProjectMismatch)
    ));
    env.svc
        .add_projects(Caller::Human, other.id, &[foreign.project_id])
        .await
        .unwrap();
    env.svc
        .move_under(Caller::Human, foreign.id, other.id)
        .await
        .unwrap();
    // A task spanning projects cannot become a child.
    let wide = env.task(Caller::Human, "wide").await;
    env.svc
        .add_projects(Caller::Human, wide.id, &[foreign.project_id])
        .await
        .unwrap();
    assert!(matches!(
        env.svc.move_under(Caller::Human, wide.id, other.id).await,
        Err(TaskError::ChildExtraProjects)
    ));
});

/// Rounds of each race below; every round starts from fresh tasks.
const RACES: usize = 25;

impl Env {
    /// A child of `parent`, created by the human.
    async fn child(&self, parent: &Task, title: &str) -> Task {
        self.svc
            .create(
                Caller::Human,
                NewTask {
                    project_id: parent.project_id,
                    parent_id: Some(parent.id),
                    title: title.into(),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap()
    }

    /// Ancestors of `t`, nearest first, stopping after `limit` (a cycle never ends).
    async fn ancestors(&self, t: &Task, limit: usize) -> Vec<TaskId> {
        let mut out = Vec::new();
        let mut up = t.parent_id;
        while let Some(p) = up {
            out.push(p);
            if out.len() >= limit {
                break;
            }
            up = self.store.get_task(p).await.unwrap().unwrap().parent_id;
        }
        out
    }
}

store_matrix!(
    crossed_moves_never_make_a_cycle,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        env.session("mac").await;
        for round in 0..RACES {
            let a_top = env.task(Caller::Human, &format!("A {round}")).await;
            let a = env.child(&a_top, "a").await;
            let b_top = env.task(Caller::Human, &format!("B {round}")).await;
            let b = env.child(&b_top, "b").await;
            // A under b while B under a: both at once would close A → b → B → a → A.
            let (one, two) = tokio::join!(
                env.svc.move_under(Caller::Human, a_top.id, b.id),
                env.svc.move_under(Caller::Human, b_top.id, a.id),
            );
            assert!(
                one.is_ok() != two.is_ok(),
                "round {round}: exactly one move wins ({one:?}, {two:?})"
            );
            let refused = if one.is_ok() { two } else { one };
            assert!(
                matches!(refused, Err(TaskError::ParentIsDescendant)),
                "round {round}: {refused:?}"
            );
            for t in [&a_top, &b_top] {
                let t = env.store.get_task(t.id).await.unwrap().unwrap();
                let up = env.ancestors(&t, 10).await;
                assert!(
                    up.len() < 10 && !up.contains(&t.id),
                    "round {round}: a cycle"
                );
            }
        }
    }
);

store_matrix!(
    racing_links_keep_the_target_under_the_limit,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        env.session("mac").await;
        for round in 0..RACES {
            let target = env.task(Caller::Human, &format!("target {round}")).await;
            let mut add = Vec::new();
            for i in 0..MAX_LINKS - 1 {
                add.push((
                    env.task(Caller::Human, &format!("old {i}")).await.id,
                    LinkKind::Relates,
                ));
            }
            env.svc
                .relate(Caller::Human, target.id, &add, &[])
                .await
                .unwrap();
            let x = env.task(Caller::Human, "x").await;
            let y = env.task(Caller::Human, "y").await;
            // Two different tasks each take the target's last free link.
            let link = [(target.id, LinkKind::Relates)];
            let (one, two) = tokio::join!(
                env.svc.relate(Caller::Human, x.id, &link, &[]),
                env.svc.relate(Caller::Human, y.id, &link, &[]),
            );
            assert!(
                one.is_ok() != two.is_ok(),
                "round {round}: exactly one link fits ({one:?}, {two:?})"
            );
            let refused = if one.is_ok() { two } else { one };
            assert!(
                matches!(refused, Err(TaskError::TooManyLinks(t)) if t == target.id),
                "round {round}: {refused:?}"
            );
            assert_eq!(
                env.store.task_links(target.id).await.unwrap().len(),
                MAX_LINKS as usize,
                "round {round}"
            );
        }
    }
);

store_matrix!(
    a_duplicate_racing_completion_is_all_or_nothing,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let worker = env.session("linux").await;
        for round in 0..RACES {
            // Each round needs a fresh target so incoming duplicate links do not exhaust
            // its link limit across otherwise independent races.
            let original = env.task(Caller::Human, &format!("original {round}")).await;
            let t = env.task(Caller::Human, &format!("racing {round}")).await;
            env.svc.claim(&worker, t.id).await.unwrap();
            let dup = [(original.id, LinkKind::Duplicate)];
            let (marked, finished) = tokio::join!(
                env.svc.relate(Caller::Human, t.id, &dup, &[]),
                env.svc.complete(
                    &worker,
                    t.id,
                    Completion {
                        summary: "done".into(),
                        ..Completion::default()
                    },
                ),
            );
            let now = env.store.get_task(t.id).await.unwrap().unwrap();
            let linked = !env.store.task_links(t.id).await.unwrap().is_empty();
            match now.status {
                TaskStatus::Done => {
                    assert!(finished.is_ok(), "round {round}: {finished:?}");
                    assert!(
                        matches!(marked, Err(TaskError::DuplicateOfDone)),
                        "round {round}: {marked:?}"
                    );
                    assert!(
                        !linked,
                        "round {round}: a done task was linked as a duplicate"
                    );
                }
                TaskStatus::Cancelled => {
                    assert!(marked.is_ok(), "round {round}: {marked:?}");
                    assert!(finished.is_err(), "round {round}");
                    assert!(linked, "round {round}: cancelled without its link");
                    let thread = env.store.task_thread(t.id).await.unwrap();
                    assert!(
                        thread.iter().any(|m| m.body.starts_with("Duplicate of")),
                        "round {round}: no note"
                    );
                }
                other => panic!("round {round}: unexpected status {other}"),
            }
        }
    }
);

impl Env {
    /// `worker` claims `t` and blocks it waiting on `target`.
    async fn block_on(&self, worker: &Resolved, t: TaskId, target: TaskId) {
        self.svc.claim(worker, t).await.unwrap();
        self.svc
            .block_with(
                worker,
                t,
                BlockInput {
                    ask: None,
                    options: None,
                    reason: Some("needs the other one".into()),
                    waiting_on: Some(WaitingOn::Task(target)),
                    unblock: None,
                    until: None,
                },
            )
            .await
            .unwrap();
    }
}

store_matrix!(
    a_move_never_makes_a_task_wait_on_its_ancestor,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let worker = env.session("linux").await;

        // The moved task itself waits on the new parent.
        let parent = env.task(Caller::Human, "parent").await;
        let waiter = env.task(Caller::Human, "waiter").await;
        env.block_on(&worker, waiter.id, parent.id).await;
        let err = env
            .svc
            .move_under(Caller::Human, waiter.id, parent.id)
            .await
            .unwrap_err();
        assert!(
            matches!(&err, TaskError::MoveMakesAncestorWait { task, .. } if *task == waiter.id),
            "{err:?}"
        );
        assert!(err.to_string().contains("\"waiter\""), "{err}");

        // A subtask of the moved task waits on an ancestor of the new parent.
        let top = env.task(Caller::Human, "top").await;
        let mid = env.child(&top, "mid").await;
        let moved = env.task(Caller::Human, "moved").await;
        let deep = env.child(&moved, "deep").await;
        env.block_on(&worker, deep.id, top.id).await;
        let err = env
            .svc
            .move_under(Caller::Human, moved.id, mid.id)
            .await
            .unwrap_err();
        assert!(
            matches!(&err, TaskError::MoveMakesAncestorWait { task, .. } if *task == deep.id),
            "{err:?}"
        );
        assert!(err.to_string().contains("\"deep\""), "{err}");
        for t in [&waiter, &moved] {
            let now = env.store.get_task(t.id).await.unwrap().unwrap();
            assert_eq!(now.parent_id, None, "nothing moved");
        }

        // A wait on a task outside the new ancestry is fine.
        let elsewhere = env.task(Caller::Human, "elsewhere").await;
        let fine = env.task(Caller::Human, "fine").await;
        env.block_on(&worker, fine.id, elsewhere.id).await;
        env.svc
            .move_under(Caller::Human, fine.id, parent.id)
            .await
            .unwrap();
    }
);

fn followups(titles: &[&str]) -> Vec<FollowUp> {
    titles
        .iter()
        .map(|t| FollowUp {
            title: (*t).into(),
            body: "left for later".into(),
        })
        .collect()
}

fn done(summary: &str) -> Completion {
    Completion {
        summary: summary.into(),
        ..Completion::default()
    }
}

store_matrix!(
    complete_files_followups_and_dedupes_open_tasks,
    |store| async move {
        let env = Env::new(store);
        let creator = env.session("mac").await;
        let worker = env.session("linux").await;
        let existing = env.task(Caller::Agent(&creator), "Rate-limit signup").await;
        let work = env.task(Caller::Agent(&creator), "Ship login").await;
        env.svc.claim(&worker, work.id).await.unwrap();
        env.clock.advance(Duration::seconds(1));
        let (completed, filed) = env
            .svc
            .complete_with_followups(
                &worker,
                work.id,
                done("shipped"),
                // The same title as the completed task is not a match: it is done now.
                followups(&[
                    "  rate-LIMIT   signup ",
                    "Add audit log",
                    "add AUDIT log",
                    "Ship login",
                ]),
            )
            .await
            .unwrap();
        assert_eq!(completed.status, TaskStatus::Done);
        assert_eq!(filed.len(), 4);
        assert_eq!(filed[0].1, FollowUpOutcome::Linked(existing.id));
        let FollowUpOutcome::Created(audit) = filed[1].1.clone() else {
            panic!("expected Created, got {:?}", filed[1].1);
        };
        // A repeat within one call links the task the call just filed.
        assert_eq!(filed[2].1, FollowUpOutcome::Linked(audit));
        assert!(matches!(filed[3].1, FollowUpOutcome::Created(id) if id != work.id));

        let new = env.store.get_task(audit).await.unwrap().unwrap();
        assert_eq!(new.title, "Add audit log");
        assert_eq!(new.parent_id, None, "a follow-up is top-level");
        assert_eq!(new.priority, Priority::Low);
        assert_eq!(new.project_id, work.project_id);
        assert_eq!(
            new.status,
            TaskStatus::Backlog,
            "a follow-up waits in the backlog"
        );
        assert!(!new.sanctioned);

        // Each follow-up points at the completed task, even one another agent created.
        for id in [existing.id, audit] {
            let links = env.svc.related(id).await.unwrap();
            assert_eq!(links.len(), 1, "{links:?}");
            assert_eq!(links[0].other.id, work.id);
            assert_eq!(links[0].link.kind, LinkKind::FollowUp);
            assert!(links[0].outgoing, "the follow-up holds the link");
        }
        assert_eq!(env.svc.related(work.id).await.unwrap().len(), 3);
    }
);

store_matrix!(
    complete_refuses_bad_followups_before_completing,
    |store| async move {
        let env = Env::new(store);
        let worker = env.session("linux").await;
        let work = env.task(Caller::Agent(&worker), "work").await;
        env.svc.claim(&worker, work.id).await.unwrap();
        let long = "x".repeat(SUBJECT_MAX + 1);
        let huge = FollowUp {
            title: "fine".into(),
            body: "x".repeat(BODY_LIMIT + 1),
        };
        let bad: Vec<Vec<FollowUp>> = vec![
            followups(&["a", "b", "c", "d", "e", "f"]),
            followups(&["ok", "   "]),
            followups(&[long.as_str()]),
            vec![huge],
        ];
        for list in bad {
            let err = env
                .svc
                .complete_with_followups(&worker, work.id, done("x"), list)
                .await
                .unwrap_err();
            assert!(
                matches!(err, TaskError::InvalidField { .. } | TaskError::Message(_)),
                "{err:?}"
            );
            let now = env.store.get_task(work.id).await.unwrap().unwrap();
            assert_eq!(now.status, TaskStatus::Claimed, "nothing was completed");
        }
        let (_, filed) = env
            .svc
            .complete_with_followups(
                &worker,
                work.id,
                done("x"),
                followups(&["a", "b", "c", "d", "e"]),
            )
            .await
            .unwrap();
        assert!(
            filed
                .iter()
                .all(|(_, o)| matches!(o, FollowUpOutcome::Created(_))),
            "{filed:?}"
        );
        assert_eq!(env.svc.related(work.id).await.unwrap().len(), 5);
    }
);

store_matrix!(
    followup_keeps_an_existing_link_of_the_pair,
    |store| async move {
        let env = Env::new(store);
        let creator = env.session("mac").await;
        let worker = env.session("linux").await;
        let work = env.task(Caller::Agent(&creator), "Ship login").await;
        let waiter = env.task(Caller::Agent(&creator), "Roll out login").await;
        env.relate(
            Caller::Agent(&creator),
            waiter.id,
            &[(work.id, LinkKind::BlockedBy)],
            &[],
        )
        .await
        .unwrap();
        env.svc.claim(&worker, work.id).await.unwrap();
        let (_, filed) = env
            .svc
            .complete_with_followups(
                &worker,
                work.id,
                done("shipped"),
                followups(&["roll out login"]),
            )
            .await
            .unwrap();
        assert_eq!(filed[0].1, FollowUpOutcome::Linked(waiter.id));
        let links = env.svc.related(waiter.id).await.unwrap();
        assert_eq!(links.len(), 1, "{links:?}");
        assert_eq!(
            links[0].link.kind,
            LinkKind::BlockedBy,
            "the dependency stands"
        );
    }
);
