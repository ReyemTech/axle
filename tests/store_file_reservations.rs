//! Advisory file reservations: declaring a task's paths (holder only, replace semantics,
//! append-only history), which reservations are live (lease, status, holder), the project
//! filter, and reservations following project and agent folds.

#[macro_use]
mod common;

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::domain::{
    Actor, Adoption, ProjectId, SessionId, Task, TaskEvent, TaskEventKind, TaskId, TokenId,
};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{Caller, ClaimOutcome, Completion, NewTask, TaskService};
use axle::store::{LiveReservation, PathsDeclaration, PathsDeclared, ReservationSource, Store};
use serde_json::json;
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-11-28 9:00 UTC);
const PROJECT: &str = "github.com/reyemtech/axle";
const OTHER: &str = "github.com/reyemtech/other";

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

    async fn session_in(&self, key: &str, folder: Option<&str>, host: &str) -> Resolved {
        let token = common::token(&*self.store).await;
        self.session_with(token, key, folder, host).await
    }

    /// A session of `(key, host, claude-code)` on the machine with `token`.
    async fn session_with(
        &self,
        token: TokenId,
        key: &str,
        folder: Option<&str>,
        host: &str,
    ) -> Resolved {
        IdentityService::resolve(
            &*self.store,
            &*self.clock,
            IdentityInput {
                project_key: Some(key.into()),
                folder: folder.map(str::to_string),
                host: host.into(),
                harness: "claude-code".into(),
                session: SessionId::new(),
                token,
            },
        )
        .await
        .unwrap()
    }

    async fn session(&self, host: &str) -> Resolved {
        self.session_in(PROJECT, None, host).await
    }

    async fn task(&self, by: &Resolved, title: &str) -> Task {
        self.svc
            .create(
                Caller::Agent(by),
                NewTask {
                    project_id: project_of(by),
                    title: title.into(),
                    requires_plan: Some(false),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap()
    }

    async fn claimed(&self, by: &Resolved, title: &str) -> Task {
        let t = self.task(by, title).await;
        self.claim(by, t.id).await
    }

    async fn claim(&self, by: &Resolved, id: TaskId) -> Task {
        match self.svc.claim(by, id).await.unwrap() {
            ClaimOutcome::Claimed(t) => t,
            other => panic!("expected Claimed, got {other:?}"),
        }
    }

    async fn declare(&self, by: &Resolved, task: TaskId, paths: &[&str]) -> Option<PathsDeclared> {
        let paths: Vec<String> = paths.iter().map(|s| s.to_string()).collect();
        self.store
            .declare_paths(&PathsDeclaration {
                task,
                session: by.session.id,
                actor: Actor::Agent(by.agent.id, by.session.id),
                paths: &paths,
                now: self.clock.now(),
                token: Some(by.session.token_id),
            })
            .await
            .unwrap()
    }

    async fn live(&self, project: Option<ProjectId>) -> Vec<LiveReservation> {
        self.store
            .live_reservations(project, self.clock.now())
            .await
            .unwrap()
    }

    /// `(task, paths)` of every live reservation.
    async fn live_paths(&self, project: Option<ProjectId>) -> Vec<(TaskId, Vec<String>)> {
        self.live(project)
            .await
            .into_iter()
            .map(|r| (r.task.id, r.paths))
            .collect()
    }

    async fn path_events(&self, task: TaskId) -> Vec<TaskEvent> {
        self.store
            .task_events(task)
            .await
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == TaskEventKind::PathsDeclared)
            .collect()
    }
}

fn project_of(r: &Resolved) -> ProjectId {
    r.project.as_ref().expect("has a project").id
}

fn strings(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

store_matrix!(
    the_holder_declares_and_the_reservation_is_live,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session("mac").await;
        let t = env.claimed(&a, "store work").await;
        let out = env
            .declare(&a, t.id, &["src/store/**", "tests/ui.rs"])
            .await
            .expect("the holder may declare");
        assert_eq!(out.task.id, t.id);
        assert_eq!(out.paths, strings(&["src/store/**", "tests/ui.rs"]));
        assert_eq!(out.added, out.paths);
        assert!(out.removed.is_empty());

        let live = env.live(Some(project_of(&a))).await;
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].task.id, t.id);
        assert_eq!(live[0].task.title, "store work");
        assert_eq!(live[0].source, ReservationSource::Declared);
        assert_eq!(live[0].paths, strings(&["src/store/**", "tests/ui.rs"]));

        let events = env.path_events(t.id).await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].actor, Actor::Agent(a.agent.id, a.session.id));
        assert_eq!(
            events[0].payload,
            Some(json!({
                "paths": ["src/store/**", "tests/ui.rs"],
                "added": ["src/store/**", "tests/ui.rs"],
                "removed": [],
            }))
        );
        assert_eq!(
            events[0].note.as_deref(),
            Some("Declared paths: src/store/**, tests/ui.rs")
        );
    }
);

store_matrix!(
    a_declaration_replaces_the_set_and_records_each_change,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session("mac").await;
        let t = env.claimed(&a, "work").await;
        env.declare(&a, t.id, &["a/**", "b.rs"]).await.unwrap();
        env.clock.advance(Duration::minutes(1));
        let out = env.declare(&a, t.id, &["b.rs", "c.rs"]).await.unwrap();
        assert_eq!(out.paths, strings(&["b.rs", "c.rs"]));
        assert_eq!(out.added, strings(&["c.rs"]));
        assert_eq!(out.removed, strings(&["a/**"]));
        assert!(out.changed());
        // The same set again changes nothing and records nothing.
        let same = env.declare(&a, t.id, &["c.rs", "b.rs"]).await.unwrap();
        assert!(!same.changed());
        assert_eq!(same.paths, strings(&["b.rs", "c.rs"]));
        // An empty set clears it.
        let cleared = env.declare(&a, t.id, &[]).await.unwrap();
        assert_eq!(cleared.removed, strings(&["b.rs", "c.rs"]));
        assert!(env.live(None).await.is_empty());

        let events = env.path_events(t.id).await;
        assert_eq!(events.len(), 3, "{events:?}");
        assert_eq!(
            events[1].payload,
            Some(json!({"paths": ["b.rs", "c.rs"], "added": ["c.rs"], "removed": ["a/**"]}))
        );
        assert_eq!(
            events[2].note.as_deref(),
            Some("Cleared the declared paths")
        );
    }
);

store_matrix!(only_the_holding_session_may_declare, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let a = env.session("mac").await;
    let b = env.session("linux").await;
    let held = env.claimed(&a, "held").await;
    let open = env.task(&a, "open").await;
    assert!(env.declare(&b, held.id, &["x.rs"]).await.is_none());
    assert!(env.declare(&a, open.id, &["x.rs"]).await.is_none());
    // An expired lease no longer holds it.
    env.clock.advance(Duration::minutes(16));
    assert!(env.declare(&a, held.id, &["x.rs"]).await.is_none());
    assert!(env.path_events(held.id).await.is_empty());
    assert!(env.live(None).await.is_empty());
});

store_matrix!(
    blocked_and_review_tasks_keep_their_reservations,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session("mac").await;
        let t = env.claimed(&a, "work").await;
        env.declare(&a, t.id, &["src/**"]).await.unwrap();
        env.svc
            .to_review(&a, t.id, Some("done, please look".into()))
            .await
            .unwrap();
        // Review has no lease: still live long after the claim's lease would have lapsed.
        env.clock.advance(Duration::hours(3));
        assert_eq!(env.live_paths(None).await.len(), 1);
        // A review task's holder may still change the set.
        assert!(env.declare(&a, t.id, &["src/a.rs"]).await.is_some());
    }
);

store_matrix!(
    reservations_end_with_the_lease,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session("mac").await;
        let b = env.session("linux").await;

        // Lease expiry.
        let expires = env.claimed(&a, "expires").await;
        env.declare(&a, expires.id, &["a/**"]).await.unwrap();
        // Release.
        let released = env.claimed(&a, "released").await;
        env.declare(&a, released.id, &["b/**"]).await.unwrap();
        // Done.
        let done = env.claimed(&a, "done").await;
        env.declare(&a, done.id, &["c/**"]).await.unwrap();
        // Cancelled.
        let cancelled = env.claimed(&a, "cancelled").await;
        env.declare(&a, cancelled.id, &["d/**"]).await.unwrap();
        assert_eq!(env.live_paths(None).await.len(), 4);

        env.svc.release(&a, released.id, None).await.unwrap();
        env.svc
            .complete(
                &a,
                done.id,
                Completion {
                    summary: "shipped".into(),
                    ..Completion::default()
                },
            )
            .await
            .unwrap();
        env.svc
            .cancel(Caller::Agent(&a), cancelled.id)
            .await
            .unwrap();
        let live = env.live_paths(None).await;
        assert_eq!(live, vec![(expires.id, strings(&["a/**"]))]);

        env.clock.advance(Duration::minutes(16));
        assert!(env.live(None).await.is_empty(), "the lease expired");

        // Another agent taking over the expired task does not inherit the reservation.
        let taken = env.claim(&b, expires.id).await;
        assert_eq!(taken.owner_agent_id, Some(b.agent.id));
        assert!(env.live(None).await.is_empty());
        // Its own declaration replaces the earlier holder's rows: only its glob is listed and
        // nothing of the earlier holder's set is reported as removed.
        let out = env.declare(&b, expires.id, &["z.rs"]).await.unwrap();
        assert_eq!(out.added, strings(&["z.rs"]));
        assert!(out.removed.is_empty());
        assert_eq!(
            env.live_paths(None).await,
            vec![(expires.id, strings(&["z.rs"]))]
        );
    }
);

store_matrix!(
    the_same_agent_reclaiming_gets_its_paths_back,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session("mac").await;
        let t = env.claimed(&a, "work").await;
        env.declare(&a, t.id, &["src/**"]).await.unwrap();
        env.svc.release(&a, t.id, None).await.unwrap();
        assert!(env.live(None).await.is_empty());
        // The same agent from a new session (after a restart, say).
        let again = env.session("mac").await;
        assert_eq!(again.agent.id, a.agent.id);
        env.claim(&again, t.id).await;
        assert_eq!(
            env.live_paths(None).await,
            vec![(t.id, strings(&["src/**"]))]
        );
    }
);

store_matrix!(live_reservations_filter_by_project, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let a = env.session("mac").await;
    let o = env.session_in(OTHER, None, "mac").await;
    let mine = env.claimed(&a, "mine").await;
    let theirs = env.claimed(&o, "theirs").await;
    env.declare(&a, mine.id, &["src/**"]).await.unwrap();
    env.declare(&o, theirs.id, &["src/**"]).await.unwrap();
    assert_eq!(
        env.live_paths(Some(project_of(&a))).await,
        vec![(mine.id, strings(&["src/**"]))]
    );
    assert_eq!(
        env.live_paths(Some(project_of(&o))).await,
        vec![(theirs.id, strings(&["src/**"]))]
    );
    let mut all: Vec<TaskId> = env.live(None).await.iter().map(|r| r.task.id).collect();
    all.sort();
    let mut want = vec![mine.id, theirs.id];
    want.sort();
    assert_eq!(all, want);
});

store_matrix!(
    reservations_follow_a_folded_project_and_agent,
    |store: Arc<dyn Store>| async move {
        const FOLDER: &str = "0123456789abcdef";
        let env = Env::new(store);
        let local = env
            .session_in("local/mac/axl-saas", Some(FOLDER), "mac")
            .await;
        let local_project = project_of(&local);
        let t = env.claimed(&local, "local work").await;
        env.declare(&local, t.id, &["src/**"]).await.unwrap();
        // The folder gains a git remote and is adopted: the project and the local agent fold
        // into the git project and its agent of the same host and harness.
        let survivor = env
            .session_in("github.com/acme/axle-saas", None, "mac")
            .await;
        let git = project_of(&survivor);
        let other = env.claimed(&survivor, "git work").await;
        env.declare(&survivor, other.id, &["src/a.rs"])
            .await
            .unwrap();
        env.session_in("github.com/acme/axle-saas", Some(FOLDER), "mac")
            .await;
        let out = IdentityService::adopt(&*env.store, &*env.clock, local_project)
            .await
            .unwrap();
        assert!(matches!(out, Adoption::Merged(_)), "{out:?}");

        // Both tasks are the survivor project's, still held by the (surviving) agent, so both
        // reservations stay live there; the folded id reads as the survivor.
        let mut ids: Vec<TaskId> = env
            .live(Some(git))
            .await
            .iter()
            .map(|r| r.task.id)
            .collect();
        ids.sort();
        let mut want = vec![t.id, other.id];
        want.sort();
        assert_eq!(ids, want);
        assert_eq!(env.live(Some(local_project)).await.len(), 2);
        // The folded identity still holds the task and may replace its set.
        let out = env.declare(&local, t.id, &["src/b.rs"]).await.unwrap();
        assert_eq!(out.removed, strings(&["src/**"]));
        assert_eq!(out.task.project_id, git);
    }
);

store_matrix!(reservations_follow_a_renamed_host, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let machine = common::token(&*env.store).await;
    let a = env.session_with(machine, PROJECT, None, "Mac").await;
    let t = env.claimed(&a, "work").await;
    env.declare(&a, t.id, &["src/**"]).await.unwrap();

    env.store
        .rename_host(machine, "MacMini", env.clock.now())
        .await
        .unwrap();
    let task = env.store.get_task(t.id).await.unwrap().unwrap();
    assert_ne!(task.owner_agent_id, Some(a.agent.id), "the claim moved");
    // The reservation moved with the claim: still live, still the holder's.
    assert_eq!(
        env.live_paths(None).await,
        vec![(t.id, strings(&["src/**"]))]
    );
    // The running session keeps declaring, with nothing reported as stale.
    let out = env.declare(&a, t.id, &["src/**", "x.rs"]).await.unwrap();
    assert_eq!(out.added, strings(&["x.rs"]));
    assert!(out.removed.is_empty());
});

store_matrix!(
    reservations_follow_only_the_renamed_machines_claims,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let first = common::token(&*env.store).await;
        let second = common::token(&*env.store).await;
        // Two machines both called "Mac": one agent, sessions from two tokens at once.
        let a = env.session_with(first, PROJECT, None, "Mac").await;
        env.clock.advance(Duration::seconds(5));
        let b = env.session_with(second, PROJECT, None, "Mac").await;
        assert_eq!(a.agent.id, b.agent.id);
        let ta = env.claimed(&a, "first machine").await;
        let tb = env.claimed(&b, "second machine").await;
        env.declare(&a, ta.id, &["a/**"]).await.unwrap();
        env.declare(&b, tb.id, &["b/**"]).await.unwrap();
        env.clock.advance(Duration::seconds(5));
        env.store
            .touch_heartbeat(a.session.id, env.clock.now())
            .await
            .unwrap();

        let done = env
            .store
            .rename_host(second, "MacMini", env.clock.now())
            .await
            .unwrap();
        assert!(done.agents[0].shared, "{done:?}");
        let moved = env.store.get_task(tb.id).await.unwrap().unwrap();
        assert_ne!(moved.owner_agent_id, Some(a.agent.id));
        let kept = env.store.get_task(ta.id).await.unwrap().unwrap();
        assert_eq!(kept.owner_agent_id, Some(a.agent.id));
        // Both reservations stay live, each with its own holder.
        let mut live = env.live_paths(None).await;
        live.sort();
        let mut want = vec![(ta.id, strings(&["a/**"])), (tb.id, strings(&["b/**"]))];
        want.sort();
        assert_eq!(live, want);
    }
);

// The prepared overlap rule (`PreparedReservations`, every glob compiled once) answers as
// `overlaps_with` does, over literal paths, `dir/**`, wildcard segments, braces and escaped
// file names, across two projects and stacked PRs of one task.
store_matrix!(prepared_overlaps_match_overlaps_with, |store| async move {
    use axle::store::{PreparedReservations, overlaps_with, paths_of};
    let env = Env::new(store);
    let a = env.session("mac").await;
    let base = env.task(&a, "base").await;
    let other_project = ProjectId::new();
    let task = |n: u128, project: ProjectId| Task {
        id: uuid::Uuid::from_u128(n).into(),
        project_id: project,
        ..base.clone()
    };
    let p = base.project_id;
    let entry = |t: &Task, source, pr: Option<i64>, paths: &[&str]| LiveReservation {
        task: t.clone(),
        source,
        paths: paths.iter().map(|s| s.to_string()).collect(),
        pr,
        project_id: t.project_id,
    };
    let (t1, t2, t3, t4, t5) = (
        task(1, p),
        task(2, p),
        task(3, p),
        task(4, other_project),
        task(5, p),
    );
    let live = vec![
        entry(
            &t1,
            ReservationSource::Declared,
            None,
            &["src/store/**", "tests/*_ui.rs"],
        ),
        entry(
            &t1,
            ReservationSource::Pr,
            Some(10),
            &["src/store/mod.rs", "docs/a.md"],
        ),
        entry(
            &t2,
            ReservationSource::Pr,
            Some(11),
            &["src/store/sqlite/mod.rs"],
        ),
        entry(
            &t2,
            ReservationSource::Pr,
            Some(12),
            &["tests/x_ui.rs", "README[[]1].md"],
        ),
        entry(
            &t3,
            ReservationSource::Declared,
            None,
            &["{docs,web}/*.md", "README?1].md"],
        ),
        entry(&t4, ReservationSource::Pr, Some(13), &["src/store/mod.rs"]),
        entry(
            &t5,
            ReservationSource::Declared,
            None,
            &["src/ui/[ab]*.rs", "bad/[x"],
        ),
        entry(
            &t5,
            ReservationSource::Pr,
            Some(14),
            &["src/ui/alpha.rs", "other/z.rs"],
        ),
    ];
    let prepared = PreparedReservations::new(&live);
    let counts = prepared.overlap_counts();
    for r in &live {
        let mine = paths_of(r.task.id, &live);
        let want = overlaps_with(r.task.id, r.task.project_id, &mine, &live).len();
        assert_eq!(counts.get(&r.task.id), Some(&want), "{}", r.task.id);
    }
    assert_eq!(counts.len(), 5);
    let mut pairs = 0;
    for (i, r) in live.iter().enumerate() {
        for (j, theirs) in live.iter().enumerate() {
            let want = overlaps_with(
                r.task.id,
                r.task.project_id,
                &r.paths,
                std::slice::from_ref(theirs),
            )
            .pop();
            let got = prepared.overlap_between(i, j);
            pairs += usize::from(got.is_some());
            assert_eq!(got, want, "{i} x {j}");
        }
    }
    assert!(pairs > 4, "the fixture overlaps: {pairs}");
});
