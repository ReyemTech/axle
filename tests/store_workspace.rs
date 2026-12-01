//! Task workspaces (resume after compaction): automatic capture onto held tasks, the explicit
//! override and its pin, the guard, resume lease renewal that never steals, and a workspace
//! following a folded agent to its survivor.

#[macro_use]
mod common;

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::domain::{
    Actor, Adoption, Eligibility, PlanState, ProjectId, SessionId, Task, TaskEvent, TaskEventKind,
    TaskStatus,
};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{
    Caller, ClaimOutcome, Completion, NewTask, ResumeLease, TaskError, TaskService, WorkspaceInput,
};
use axle::store::Store;
use serde_json::json;
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-11-28 9:00 UTC);
const PROJECT: &str = "github.com/reyemtech/axle";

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

    async fn session_in(&self, key: &str, folder: Option<&str>, host: &str) -> Resolved {
        IdentityService::resolve(
            &*self.store,
            &*self.clock,
            IdentityInput {
                project_key: Some(key.into()),
                folder: folder.map(str::to_string),
                host: host.into(),
                harness: "claude-code".into(),
                session: SessionId::new(),
                token: common::token(&*self.store).await,
            },
        )
        .await
        .unwrap()
    }

    async fn session(&self, host: &str) -> Resolved {
        self.session_in(PROJECT, None, host).await
    }

    async fn task(&self, by: &Resolved, requires_plan: bool) -> Task {
        self.svc
            .create(
                Caller::Agent(by),
                NewTask {
                    project_id: project_of(by),
                    title: "ship the resume block".into(),
                    eligibility: Eligibility::default(),
                    requires_plan: Some(requires_plan),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap()
    }

    async fn claimed(&self, by: &Resolved, requires_plan: bool) -> Task {
        let t = self.task(by, requires_plan).await;
        match self.svc.claim(by, t.id).await.unwrap() {
            ClaimOutcome::Claimed(t) => t,
            other => panic!("expected Claimed, got {other:?}"),
        }
    }

    async fn workspace_events(&self, task: &Task) -> Vec<TaskEvent> {
        self.store
            .task_events(task.id)
            .await
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == TaskEventKind::Workspace)
            .collect()
    }
}

fn project_of(r: &Resolved) -> ProjectId {
    r.project.as_ref().expect("has a project").id
}

fn ws(path: &str, branch: Option<&str>) -> WorkspaceInput {
    WorkspaceInput::new(path, branch).unwrap()
}

store_matrix!(
    capture_records_held_tasks_once_and_appends_events,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session("mac").await;
        let b = env.session("linux").await;
        let t1 = env.claimed(&a, false).await;
        let t2 = env.claimed(&a, true).await; // planning counts as held
        let other = env.claimed(&b, false).await;
        let open = env.task(&a, false).await;

        let main = ws("/Users/me/axle", Some("main"));
        assert_eq!(env.svc.capture_workspace(&a, &main).await.unwrap(), 2);
        for t in [&t1, &t2] {
            let w = env.svc.workspace(t.id).await.unwrap().expect("recorded");
            assert_eq!(
                (w.host.as_str(), w.path.as_str(), w.branch.as_deref()),
                ("mac", "/Users/me/axle", Some("main"))
            );
            assert!(!w.explicit);
            let events = env.workspace_events(t).await;
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].actor, Actor::Agent(a.agent.id, a.session.id));
            assert_eq!(
                events[0].payload,
                Some(json!({
                    "workspace": {"host": "mac", "path": "/Users/me/axle", "branch": "main"},
                    "previous": null,
                    "source": "auto",
                }))
            );
        }
        // Not held by this session, or not held at all: untouched.
        assert!(env.svc.workspace(other.id).await.unwrap().is_none());
        assert!(env.svc.workspace(open.id).await.unwrap().is_none());

        // The same report again changes nothing and appends nothing.
        assert_eq!(env.svc.capture_workspace(&a, &main).await.unwrap(), 0);
        assert_eq!(env.workspace_events(&t1).await.len(), 1);

        // A new branch is a change, recorded with the value it replaced.
        env.clock.advance(Duration::minutes(1));
        let feat = ws("/Users/me/axle", Some("feat/x"));
        assert_eq!(env.svc.capture_workspace(&a, &feat).await.unwrap(), 2);
        let events = env.workspace_events(&t1).await;
        assert_eq!(events.len(), 2);
        assert_eq!(
            events[1].payload.as_ref().unwrap()["previous"],
            json!({"host": "mac", "path": "/Users/me/axle", "branch": "main"})
        );
        let w = env.svc.workspace(t1.id).await.unwrap().unwrap();
        assert_eq!(w.branch.as_deref(), Some("feat/x"));
        assert_eq!(w.updated_at, T0 + Duration::minutes(1));

        // A done task is no longer held.
        env.svc
            .complete(
                &a,
                t1.id,
                Completion {
                    summary: "done".into(),
                    ..Completion::default()
                },
            )
            .await
            .unwrap();
        env.svc
            .capture_workspace(&a, &ws("/tmp/elsewhere", None))
            .await
            .unwrap();
        let w = env.svc.workspace(t1.id).await.unwrap().unwrap();
        assert_eq!(w.path, "/Users/me/axle");
    }
);

store_matrix!(
    an_explicit_workspace_wins_until_the_owner_changes,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session("mac").await;
        let t = env.claimed(&a, false).await;
        env.svc
            .capture_workspace(&a, &ws("/repo", Some("main")))
            .await
            .unwrap();
        let sub = ws("/repo/.claude/worktrees/agent-1", Some("feat/sub"));
        env.svc.set_workspace(&a, t.id, &sub).await.unwrap();
        let w = env.svc.workspace(t.id).await.unwrap().unwrap();
        assert!(w.explicit);
        assert_eq!(w.path, "/repo/.claude/worktrees/agent-1");
        let events = env.workspace_events(&t).await;
        assert_eq!(
            events.last().unwrap().payload.as_ref().unwrap()["source"],
            "explicit"
        );

        // The coordinator's own folder does not overwrite it...
        assert_eq!(
            env.svc
                .capture_workspace(&a, &ws("/repo", Some("main")))
                .await
                .unwrap(),
            0
        );
        assert!(env.svc.workspace(t.id).await.unwrap().unwrap().explicit);
        // ...but a report from that same path updates the branch and keeps the pin.
        env.svc
            .capture_workspace(
                &a,
                &ws("/repo/.claude/worktrees/agent-1", Some("feat/sub-2")),
            )
            .await
            .unwrap();
        let w = env.svc.workspace(t.id).await.unwrap().unwrap();
        assert_eq!(w.branch.as_deref(), Some("feat/sub-2"));
        assert!(w.explicit);
        // Setting the same value again is a no-op.
        let n = env.workspace_events(&t).await.len();
        env.svc
            .set_workspace(
                &a,
                t.id,
                &ws("/repo/.claude/worktrees/agent-1", Some("feat/sub-2")),
            )
            .await
            .unwrap();
        assert_eq!(env.workspace_events(&t).await.len(), n);

        // A new owner: automatic capture applies again.
        env.svc.release(&a, t.id, None).await.unwrap();
        let b = env.session("linux").await;
        match env.svc.claim(&b, t.id).await.unwrap() {
            ClaimOutcome::Claimed(_) => {}
            other => panic!("{other:?}"),
        }
        env.svc
            .capture_workspace(&b, &ws("/home/b/axle", None))
            .await
            .unwrap();
        let w = env.svc.workspace(t.id).await.unwrap().unwrap();
        assert_eq!(
            (w.host.as_str(), w.path.as_str()),
            ("linux", "/home/b/axle")
        );
        assert!(!w.explicit);
    }
);

store_matrix!(only_the_creator_or_holder_sets_a_workspace, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let creator = env.session("mac").await;
    let holder = env.session("linux").await;
    let stranger = env.session("pi").await;
    let t = env.task(&creator, false).await;
    env.svc.claim(&holder, t.id).await.unwrap();
    let place = ws("/w", Some("b"));
    assert!(matches!(
        env.svc.set_workspace(&stranger, t.id, &place).await,
        Err(TaskError::NotOwner)
    ));
    assert!(env.svc.workspace(t.id).await.unwrap().is_none());
    env.svc.set_workspace(&creator, t.id, &place).await.unwrap();
    assert_eq!(env.svc.workspace(t.id).await.unwrap().unwrap().host, "mac");
    env.svc
        .set_workspace(&holder, t.id, &ws("/x", None))
        .await
        .unwrap();
    assert_eq!(
        env.svc.workspace(t.id).await.unwrap().unwrap().host,
        "linux"
    );
    env.svc
        .complete(
            &holder,
            t.id,
            Completion {
                summary: "done".into(),
                ..Completion::default()
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        env.svc.set_workspace(&creator, t.id, &place).await,
        Err(TaskError::Closed(TaskStatus::Done))
    ));
});

#[test]
fn workspace_input_is_checked() {
    assert!(WorkspaceInput::new("relative/path", None).is_err());
    assert!(WorkspaceInput::new("/a\nb", None).is_err());
    assert!(WorkspaceInput::new("/a", Some("has space")).is_err());
    assert!(WorkspaceInput::new(&format!("/{}", "a".repeat(1100)), None).is_err());
    // Invisible formatting characters (bidi overrides, zero-width) are refused like controls.
    assert!(WorkspaceInput::new("/a\u{202E}b", None).is_err());
    assert!(WorkspaceInput::new("/a\u{200B}b", None).is_err());
    // A branch keeps to the characters git branch names use in practice.
    for bad in [
        "feat/[x]",
        "feat..x",
        "-x",
        "/x",
        "x/",
        "x.",
        "a//b",
        "feat\u{202E}x",
        "a:b",
        "a~1",
        "a^",
        "a?",
        "a*",
        "a\\b",
    ] {
        assert!(WorkspaceInput::new("/a", Some(bad)).is_err(), "{bad}");
    }
    for good in [
        "main",
        "feat/axl-12ab_c.d+e@f",
        "release/v1.2.3",
        "fix#30",
        "üñí/x",
    ] {
        assert!(WorkspaceInput::new("/a", Some(good)).is_ok(), "{good}");
    }
    let w = WorkspaceInput::new("  /a  ", Some("  ")).unwrap();
    assert_eq!((w.path.as_str(), w.branch), ("/a", None));
}

store_matrix!(
    resume_renews_expired_leases_but_never_steals,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session("mac").await;
        let mine = env.claimed(&a, false).await;
        let taken = env.claimed(&a, false).await;
        let live = env.claimed(&a, false).await;
        let gated = env.claimed(&a, true).await;
        env.svc
            .propose_plan(&a, gated.id, "the plan".into(), None)
            .await
            .unwrap();
        // Twenty minutes later every 15-minute lease has expired; another agent takes one.
        env.clock.advance(Duration::minutes(20));
        let b = env.session("linux").await;
        match env.svc.claim(&b, taken.id).await.unwrap() {
            ClaimOutcome::Claimed(_) => {}
            other => panic!("{other:?}"),
        }
        // `live` was renewed by a recent tool call.
        env.svc.renew(&a, live.id).await.unwrap();
        let out = env
            .svc
            .renew_for_resume(
                &a,
                &[mine.clone(), taken.clone(), live.clone(), gated.clone()],
            )
            .await
            .unwrap();
        let now = env.clock.now();
        let until = now + Duration::minutes(15);
        let leases: Vec<ResumeLease> = out.iter().map(|(_, l)| *l).collect();
        assert_eq!(
            leases,
            vec![
                ResumeLease::Renewed(until),
                ResumeLease::Expired,
                ResumeLease::Renewed(until),
                ResumeLease::Waiting,
            ]
        );
        let mine_now = env.store.get_task(mine.id).await.unwrap().unwrap();
        assert_eq!(mine_now.owner_session_id, Some(a.session.id));
        assert_eq!(mine_now.lease_expires_at, Some(until));
        // The task another agent claimed stays theirs.
        let taken_now = env.store.get_task(taken.id).await.unwrap().unwrap();
        assert_eq!(taken_now.owner_session_id, Some(b.session.id));
        let gated_now = env.store.get_task(gated.id).await.unwrap().unwrap();
        assert_eq!(gated_now.plan_state, PlanState::Submitted);
        assert_eq!(gated_now.lease_expires_at, None);
    }
);

store_matrix!(
    a_workspace_follows_a_folded_agent_to_its_survivor,
    |store: Arc<dyn Store>| async move {
        const FOLDER: &str = "0123456789abcdef";
        let env = Env::new(store);
        let local = env
            .session_in("local/mac/axl-saas", Some(FOLDER), "mac")
            .await;
        let local_project = project_of(&local);
        let t = env.claimed(&local, false).await;
        env.svc
            .capture_workspace(&local, &ws("/Users/me/axl-saas", Some("main")))
            .await
            .unwrap();
        // The folder gains a git remote and is adopted: the local agent folds into the git
        // project's agent of the same host and harness.
        let survivor = env
            .session_in("github.com/acme/axle-saas", None, "mac")
            .await;
        env.session_in("github.com/acme/axle-saas", Some(FOLDER), "mac")
            .await;
        let out = IdentityService::adopt(&*env.store, &*env.clock, local_project)
            .await
            .unwrap();
        assert!(matches!(out, Adoption::Merged(_)), "{out:?}");
        // The task (and its workspace) moved; a report through the folded identity is
        // recorded as the survivor's.
        assert!(env.svc.workspace(t.id).await.unwrap().is_some());
        env.svc
            .capture_workspace(&local, &ws("/Users/me/axl-saas", Some("feat/y")))
            .await
            .unwrap();
        let events = env.workspace_events(&t).await;
        assert_eq!(events.len(), 2);
        assert_eq!(
            events[1].actor,
            Actor::Agent(survivor.agent.id, local.session.id)
        );
        // An explicit set through the folded identity still passes the holder guard.
        env.svc
            .set_workspace(&local, t.id, &ws("/Users/me/wt", None))
            .await
            .unwrap();
        assert_eq!(
            env.svc.workspace(t.id).await.unwrap().unwrap().path,
            "/Users/me/wt"
        );
    }
);
