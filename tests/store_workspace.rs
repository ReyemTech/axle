//! Task workspaces (resume after compaction): automatic capture onto held tasks, the explicit
//! override and its pin, the guard, resume lease renewal that never steals, and a workspace
//! following a folded agent to its survivor.

use crate::common;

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

store_matrix!(
    tasks_at_workspace_finds_the_projects_tasks_at_one_path_or_branch,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let mac = env.session("mac").await;
        let a = env.claimed(&mac, false).await;
        let b = env.claimed(&mac, false).await;
        let c = env.claimed(&mac, false).await;
        for (t, path, branch) in [
            (&a, "/w/one", "b"),
            (&b, "/w/one", "b"),
            (&c, "/w/two", "c"),
        ] {
            env.svc
                .set_workspace(&mac, t.id, &ws(path, Some(branch)))
                .await
                .unwrap();
        }
        let other = env.session_in("github.com/acme/other", None, "mac").await;
        let o = env.claimed(&other, false).await;
        env.svc
            .set_workspace(&other, o.id, &ws("/w/one", Some("b")))
            .await
            .unwrap();
        let project = project_of(&mac);
        let mut want = vec![a.id, b.id];
        want.sort();
        assert_eq!(
            env.store
                .tasks_at_workspace(project, "mac", Some("/w/one"), None)
                .await
                .unwrap(),
            want,
            "only this project's tasks, only this exact path"
        );
        assert!(
            env.store
                .tasks_at_workspace(project, "linux", Some("/w/one"), Some("b"))
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            env.store
                .tasks_at_workspace(project, "mac", Some("/w/on"), None)
                .await
                .unwrap()
                .is_empty()
        );
        // By branch, at any path; the other project's task on the same branch is left out.
        assert_eq!(
            env.store
                .tasks_at_workspace(project, "mac", None, Some("b"))
                .await
                .unwrap(),
            want
        );
        assert_eq!(
            env.store
                .tasks_at_workspace(project, "mac", Some("/w/one"), Some("c"))
                .await
                .unwrap()
                .len(),
            3
        );
        assert!(
            env.store
                .tasks_at_workspace(project, "mac", None, None)
                .await
                .unwrap()
                .is_empty()
        );
    }
);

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

const SHA1: &str = "1111111111111111111111111111111111111111";
const SHA2: &str = "2222222222222222222222222222222222222222";

/// Links PR #7 to `task` straight in the store and gives it head `feat/pr` at `head`.
async fn open_pr(env: &Env, by: &Resolved, task: &Task, head: &str) -> axle::domain::TaskPr {
    open_pr_n(env, by, task, 7, "feat/pr", head).await
}

/// Links PR `n` to `task` straight in the store, its head `head_ref` at `head`.
async fn open_pr_n(
    env: &Env,
    by: &Resolved,
    task: &Task,
    n: i64,
    head_ref: &str,
    head: &str,
) -> axle::domain::TaskPr {
    use axle::domain::{PrLinkedBy, PrState};
    use axle::store::{LinkPrRequest, NewTaskPr, PrSnapshot};
    env.store
        .link_pr(&LinkPrRequest {
            task: task.id,
            pr: NewTaskPr {
                repo: "reyemtech/axle".into(),
                number: Some(n),
                url: format!("https://github.com/reyemtech/axle/pull/{n}"),
                linked_by: PrLinkedBy::Agent,
                project_id: None,
            },
            actor: Actor::Agent(by.agent.id, by.session.id),
            token: Some(by.session.token_id),
            now: T0,
        })
        .await
        .unwrap();
    env.store
        .update_pr_snapshot(
            &PrSnapshot {
                repo: "reyemtech/axle".into(),
                number: n,
                state: PrState::Open,
                title: "Change".into(),
                head_ref: head_ref.into(),
                head_sha: head.into(),
                base_ref: "main".into(),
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
    env.store
        .task_prs(&[task.id])
        .await
        .unwrap()
        .into_iter()
        .find(|p| p.number == Some(n))
        .expect("the linked PR")
}

store_matrix!(push_records_on_held_tasks_on_that_branch, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let a = env.session("mac").await;
    let b = env.session("linux").await;
    let mine = env.claimed(&a, false).await;
    env.svc
        .set_workspace(&a, mine.id, &ws("/w/a", Some("feat/a")))
        .await
        .unwrap();
    let elsewhere = env.claimed(&a, false).await;
    env.svc
        .set_workspace(&a, elsewhere.id, &ws("/w/b", Some("feat/b")))
        .await
        .unwrap();
    // Same branch name, another worktree (another repository): not this push.
    let twin = env.claimed(&a, false).await;
    env.svc
        .set_workspace(&a, twin.id, &ws("/w/other-repo", Some("feat/a")))
        .await
        .unwrap();
    let theirs = env.claimed(&b, false).await;
    env.svc
        .set_workspace(&b, theirs.id, &ws("/w/a", Some("feat/a")))
        .await
        .unwrap();
    assert_eq!(env.store.task_push(mine.id).await.unwrap(), None);

    let got = env
        .svc
        .record_push(&a, "/w/a", "feat/a", SHA1, true, false, None, None)
        .await
        .unwrap();
    assert_eq!(got, vec![mine.id], "only the session's task on that branch");
    let p = env
        .store
        .task_push(mine.id)
        .await
        .unwrap()
        .expect("recorded");
    assert_eq!(
        (p.branch.as_str(), p.head.as_str(), p.unpushed),
        ("feat/a", SHA1, true)
    );
    assert_eq!(p.at, T0);
    assert_eq!(env.store.task_push(elsewhere.id).await.unwrap(), None);
    assert_eq!(env.store.task_push(theirs.id).await.unwrap(), None);
    assert_eq!(env.store.task_push(twin.id).await.unwrap(), None);

    // The next push replaces it.
    env.clock.advance(Duration::minutes(1));
    let upper = SHA2.to_uppercase();
    env.svc
        .record_push(&a, "/w/a", "feat/a", &upper, false, false, None, None)
        .await
        .unwrap();
    let p = env.store.task_push(mine.id).await.unwrap().unwrap();
    assert_eq!((p.head.as_str(), p.unpushed), (SHA2, false));
    assert_eq!(p.at, T0 + Duration::minutes(1));

    // The task's work moves to another worktree: the push no longer holds all of it.
    env.svc
        .set_workspace(&a, mine.id, &ws("/w/moved", Some("feat/a")))
        .await
        .unwrap();
    let moved = env.store.task_push(mine.id).await.unwrap().unwrap();
    assert_eq!((moved.head.as_str(), moved.unpushed), (SHA2, true));
    env.svc
        .set_workspace(&a, mine.id, &ws("/w/a", Some("feat/a")))
        .await
        .unwrap();

    // Nothing held on that branch: nothing recorded, no error.
    assert!(
        env.svc
            .record_push(&a, "/w/a", "feat/none", SHA1, false, false, None, None)
            .await
            .unwrap()
            .is_empty()
    );
    // Bad input is refused before the store.
    for (path, branch, head) in [
        ("/w/a", "", SHA1),
        ("/w/a", "feat/a", "abc"),
        ("/w/a", "feat/a", &"z".repeat(40)),
        ("/w/a", "..", SHA1),
        ("w/a", "feat/a", SHA1),
    ] {
        assert!(
            matches!(
                env.svc
                    .record_push(&a, path, branch, head, false, false, None, None)
                    .await,
                Err(TaskError::InvalidField { .. })
            ),
            "{path:?} {branch:?} {head:?}"
        );
    }
});

store_matrix!(
    push_matches_a_linked_pr_head_and_feeds_handoff_ready,
    |store: Arc<dyn Store>| async move {
        use axle::store::handoff_ready;
        let env = Env::new(store);
        let a = env.session("mac").await;
        let task = env.claimed(&a, false).await;
        let pr = open_pr(&env, &a, &task, SHA1).await;
        let task = env.store.get_task(task.id).await.unwrap().unwrap();
        assert!(!handoff_ready(&task, None, &pr), "no push recorded yet");

        // No workspace branch: the PR's head branch matches.
        let got = env
            .svc
            .record_push(&a, "/w/pr", "feat/pr", SHA1, true, false, None, None)
            .await
            .unwrap();
        assert_eq!(got, vec![task.id]);
        let push = env.store.task_push(task.id).await.unwrap();
        assert!(
            !handoff_ready(&task, push.as_ref(), &pr),
            "work left unpushed"
        );

        env.svc
            .record_push(&a, "/w/pr", "feat/pr", SHA2, false, false, None, None)
            .await
            .unwrap();
        let push = env.store.task_push(task.id).await.unwrap();
        assert!(
            !handoff_ready(&task, push.as_ref(), &pr),
            "PR head is not the push"
        );

        env.svc
            .record_push(&a, "/w/pr", "feat/pr", SHA1, false, false, None, None)
            .await
            .unwrap();
        let push = env.store.task_push(task.id).await.unwrap();
        assert!(handoff_ready(&task, push.as_ref(), &pr));
        let p = push.clone().unwrap();
        assert_eq!(p.session, a.session.id);
        // Once the task works on that branch in another worktree, a push of the same branch
        // name from here is another repository's.
        env.svc
            .set_workspace(&a, task.id, &ws("/w/elsewhere", Some("feat/pr")))
            .await
            .unwrap();
        assert!(
            env.svc
                .record_push(&a, "/w/pr", "feat/pr", SHA2, false, false, None, None)
                .await
                .unwrap()
                .is_empty()
        );
        // Not recorded; the move itself marked the earlier push unpushed.
        let after = env.store.task_push(task.id).await.unwrap().unwrap();
        assert_eq!((after.head.as_str(), after.unpushed), (SHA1, true));
        let other_branch = axle::store::TaskPush {
            branch: "feat/other".into(),
            ..p.clone()
        };
        assert!(
            !handoff_ready(&task, Some(&other_branch), &pr),
            "another branch's push"
        );
        let other_owner = axle::store::TaskPush {
            session: SessionId::new(),
            ..p.clone()
        };
        assert!(
            !handoff_ready(&task, Some(&other_owner), &pr),
            "an earlier owner's push"
        );

        let closed = axle::domain::TaskPr {
            state: axle::domain::PrState::Closed,
            ..pr.clone()
        };
        assert!(!handoff_ready(&task, push.as_ref(), &closed), "PR closed");

        // A finished task (no delivery stages here: straight to done) records nothing more.
        let done = env
            .svc
            .complete(
                &a,
                task.id,
                Completion {
                    summary: "shipped".into(),
                    ..Completion::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(done.status, TaskStatus::Done);
        assert!(
            env.svc
                .record_push(&a, "/w/pr", "feat/pr", SHA2, false, false, None, None)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(!handoff_ready(&done, push.as_ref(), &pr));
    }
);

store_matrix!(
    an_older_branch_invalidation_never_replaces_a_newer_push,
    |store: Arc<dyn Store>| async move {
        use axle::store::handoff_ready;
        let env = Env::new(store);
        let a = env.session("mac").await;
        let task = env.claimed(&a, false).await;
        open_pr_n(&env, &a, &task, 7, "feat/a", SHA1).await;
        let pr_b = open_pr_n(&env, &a, &task, 8, "feat/b", SHA2).await;
        env.svc
            .record_push(&a, "/w", "feat/a", SHA1, false, false, None, None)
            .await
            .unwrap();
        // One call switches the worktree to `feat/b` and pushes it: B's clean report lands
        // first, then the invalidation of A's watch.
        env.clock.advance(Duration::minutes(1));
        env.svc
            .record_push(&a, "/w", "feat/b", SHA2, false, false, None, None)
            .await
            .unwrap();
        assert!(
            env.svc
                .record_push(&a, "/w", "feat/a", SHA1, true, true, None, None)
                .await
                .unwrap()
                .is_empty(),
            "the stale invalidation matches no task"
        );
        let push = env.store.task_push(task.id).await.unwrap().unwrap();
        assert_eq!(
            (push.branch.as_str(), push.head.as_str(), push.unpushed),
            ("feat/b", SHA2, false)
        );
        let task = env.store.get_task(task.id).await.unwrap().unwrap();
        assert!(handoff_ready(&task, Some(&push), &pr_b));
        // A fresh push of another branch that left work behind replaces it: only a watch's
        // report is held back.
        env.svc
            .record_push(&a, "/w", "feat/a", SHA1, true, false, None, None)
            .await
            .unwrap();
        let push = env.store.task_push(task.id).await.unwrap().unwrap();
        assert_eq!((push.branch.as_str(), push.unpushed), ("feat/a", true));
        env.svc
            .record_push(&a, "/w", "feat/b", SHA2, false, false, None, None)
            .await
            .unwrap();
        // Unpushed work on the recorded branch still lands.
        env.svc
            .record_push(&a, "/w", "feat/b", SHA2, true, false, None, None)
            .await
            .unwrap();
        assert!(
            env.store
                .task_push(task.id)
                .await
                .unwrap()
                .unwrap()
                .unpushed
        );
    }
);

store_matrix!(
    a_report_observed_before_the_recorded_push_never_replaces_it,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session("mac").await;
        let task = env.claimed(&a, false).await;
        open_pr_n(&env, &a, &task, 7, "feat/a", SHA1).await;
        open_pr_n(&env, &a, &task, 8, "feat/b", SHA2).await;
        env.clock.advance(Duration::minutes(10));
        let (t1, t2) = (T0 + Duration::minutes(1), T0 + Duration::minutes(2));
        // A's report failed in an outage; B's push, observed later, reached the server.
        env.svc
            .record_push(&a, "/w", "feat/b", SHA2, false, false, Some(t2), None)
            .await
            .unwrap();
        // A's fresh report, retried late: older than B's, so it changes nothing.
        assert!(
            env.svc
                .record_push(&a, "/w", "feat/a", SHA1, true, false, Some(t1), None)
                .await
                .unwrap()
                .is_empty()
        );
        // Nor does an older report on the recorded branch itself.
        assert!(
            env.svc
                .record_push(&a, "/w", "feat/b", SHA2, true, false, Some(t1), None)
                .await
                .unwrap()
                .is_empty()
        );
        let push = env.store.task_push(task.id).await.unwrap().unwrap();
        assert_eq!(
            (push.branch.as_str(), push.unpushed, push.at),
            ("feat/b", false, t2)
        );
        // A report observed at the same time or later still lands.
        env.svc
            .record_push(&a, "/w", "feat/b", SHA2, true, true, Some(t2), None)
            .await
            .unwrap();
        assert!(
            env.store
                .task_push(task.id)
                .await
                .unwrap()
                .unwrap()
                .unpushed
        );
        env.svc
            .record_push(&a, "/w", "feat/b", SHA2, false, false, Some(t2), None)
            .await
            .unwrap();
        assert!(
            !env.store
                .task_push(task.id)
                .await
                .unwrap()
                .unwrap()
                .unpushed
        );

        // A workspace move marks the push unpushed at the move's time: a clean report
        // observed before the move, retried after it, cannot undo that.
        let before_move = env.clock.now();
        env.clock.advance(Duration::minutes(1));
        env.svc
            .set_workspace(&a, task.id, &ws("/w/moved", Some("feat/b")))
            .await
            .unwrap();
        assert!(
            env.svc
                .record_push(
                    &a,
                    "/w/moved",
                    "feat/b",
                    SHA2,
                    false,
                    false,
                    Some(before_move),
                    None
                )
                .await
                .unwrap()
                .is_empty()
        );
        let push = env.store.task_push(task.id).await.unwrap().unwrap();
        assert_eq!((push.unpushed, push.at), (true, t2));
    }
);

store_matrix!(
    a_new_owner_is_not_held_back_by_the_old_owner_push_time,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session("mac").await;
        let b = env.session("linux").await;
        let task = env.claimed(&a, false).await;
        open_pr_n(&env, &a, &task, 7, "feat/a", SHA1).await;
        env.clock.advance(Duration::minutes(10));
        env.svc
            .record_push(
                &a,
                "/w",
                "feat/a",
                SHA1,
                true,
                false,
                Some(T0 + Duration::minutes(9)),
                None,
            )
            .await
            .unwrap();
        env.svc.release(&a, task.id, None).await.unwrap();
        match env.svc.claim(&b, task.id).await.unwrap() {
            ClaimOutcome::Claimed(_) => {}
            other => panic!("expected Claimed, got {other:?}"),
        }
        // B's clock lags A's: its push still lands, since A's time is not B's order.
        let got = env
            .svc
            .record_push(
                &b,
                "/w",
                "feat/a",
                SHA1,
                false,
                false,
                Some(T0 + Duration::minutes(5)),
                None,
            )
            .await
            .unwrap();
        assert_eq!(got, vec![task.id]);
        let push = env.store.task_push(task.id).await.unwrap().unwrap();
        assert_eq!((push.session, push.unpushed), (b.session.id, false));
    }
);

store_matrix!(
    a_lagging_agent_clock_is_moved_into_the_server_clock,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session("mac").await;
        let task = env.claimed(&a, false).await;
        open_pr_n(&env, &a, &task, 7, "feat/a", SHA1).await;
        env.svc
            .set_workspace(&a, task.id, &ws("/w", Some("feat/a")))
            .await
            .unwrap();
        env.clock.advance(Duration::minutes(10));
        // The agent's clock runs a minute behind the server's.
        let lag = Duration::minutes(1);
        let agent = |server: OffsetDateTime| server - lag;
        let now = agent(env.clock.now());
        env.svc
            .record_push(&a, "/w", "feat/a", SHA1, false, false, Some(now), Some(now))
            .await
            .unwrap();
        // The task's work moves (server time), which marks the push unpushed.
        env.clock.advance(Duration::seconds(30));
        let moved = env.clock.now();
        env.svc
            .set_workspace(&a, task.id, &ws("/w2", Some("feat/a")))
            .await
            .unwrap();
        // A report read 10 s before the move, sent 20 s after it: still refused.
        env.clock.advance(Duration::seconds(20));
        let stale = agent(moved - Duration::seconds(10));
        assert!(
            env.svc
                .record_push(
                    &a,
                    "/w2",
                    "feat/a",
                    SHA1,
                    false,
                    false,
                    Some(stale),
                    Some(agent(env.clock.now()))
                )
                .await
                .unwrap()
                .is_empty()
        );
        // A clean push read 10 s after the move lands, although the agent's own clock puts
        // it 50 s before the move.
        let fresh = agent(moved + Duration::seconds(10));
        let got = env
            .svc
            .record_push(
                &a,
                "/w2",
                "feat/a",
                SHA1,
                false,
                false,
                Some(fresh),
                Some(agent(env.clock.now())),
            )
            .await
            .unwrap();
        assert_eq!(got, vec![task.id]);
        let push = env.store.task_push(task.id).await.unwrap().unwrap();
        assert_eq!((push.unpushed, push.at), (false, fresh));
    }
);

/// An `axl check` report at `head` whose one rule ends with `status` (and `reason`).
fn check_report(
    head: &str,
    status: axle::check::Status,
    reason: Option<&str>,
) -> axle::check::Report {
    axle::check::Report {
        head: head.into(),
        base: "b".repeat(40),
        base_ref: "origin/main".into(),
        changed_files: vec!["src/x.rs".into()],
        rules: vec![axle::check::RuleResult {
            id: "docs".into(),
            status,
            exit_code: Some(1),
            timed_out: false,
            duration_ms: 10,
            reason: reason.map(str::to_string),
            output: String::new(),
            note: None,
        }],
    }
}

store_matrix!(
    a_check_without_a_session_goes_on_the_task_of_the_branchs_pr,
    |store: Arc<dyn Store>| async move {
        use axle::check::Status;
        let env = Env::new(store);
        let owner = env.session("mac").await;
        let task = env.claimed(&owner, false).await;
        let branch = format!("fix/{}", axle::domain::short_id(task.id));
        let head = "a".repeat(40);
        let report = check_report(&head, Status::Pass, None);
        let got = env
            .svc
            .record_check_for_project(axle::service::tasks::ProjectCheck {
                project: project_of(&owner),
                branch: &branch,
                host: "creed",
                token_label: "creed-token",
                report: &report,
                specs: &[],
                dirty: false,
                review: None,
            })
            .await
            .unwrap();
        assert_eq!(got.iter().map(|t| t.id).collect::<Vec<_>>(), vec![task.id]);
        let check = env
            .store
            .latest_check(task.id, &head)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(check.actor, Actor::Human);
        let payload = check.payload.unwrap();
        assert_eq!(payload["host"], "creed");
        assert_eq!(payload["token_label"], "creed-token");
        assert_eq!(payload["current"], false);
    }
);

store_matrix!(
    a_sessionless_check_matches_a_pr_for_a_nested_project_key,
    |store: Arc<dyn Store>| async move {
        use axle::check::Status;
        use axle::domain::{PrLinkedBy, PrState};
        use axle::store::{LinkPrRequest, NewTaskPr, PrSnapshot};

        let env = Env::new(store);
        let owner = env
            .session_in("github.com/acme/mono/web", None, "mac")
            .await;
        let task = env.claimed(&owner, false).await;
        let branch = "feature/check-by-linked-pr";
        let head = "a".repeat(40);
        env.store
            .link_pr(&LinkPrRequest {
                task: task.id,
                pr: NewTaskPr {
                    repo: "acme/mono".into(),
                    number: Some(123),
                    url: "https://github.com/acme/mono/pull/123".into(),
                    linked_by: PrLinkedBy::Agent,
                    project_id: None,
                },
                actor: Actor::Agent(owner.agent.id, owner.session.id),
                token: Some(owner.session.token_id),
                now: T0,
            })
            .await
            .unwrap();
        env.store
            .update_pr_snapshot(
                &PrSnapshot {
                    repo: "acme/mono".into(),
                    number: 123,
                    state: PrState::Open,
                    title: "Nested project PR".into(),
                    head_ref: branch.into(),
                    head_sha: head.clone(),
                    base_ref: "main".into(),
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
        let report = check_report(&head, Status::Pass, None);

        let got = env
            .svc
            .record_check_for_project(axle::service::tasks::ProjectCheck {
                project: project_of(&owner),
                branch,
                host: "creed",
                token_label: "creed-token",
                report: &report,
                specs: &[],
                dirty: false,
                review: None,
            })
            .await
            .unwrap();

        assert_eq!(
            got.iter().map(|task| task.id).collect::<Vec<_>>(),
            vec![task.id]
        );
    }
);

store_matrix!(
    a_check_goes_on_held_tasks_on_its_branch_and_latest_check_reads_by_head,
    |store: Arc<dyn Store>| async move {
        use axle::check::Status;
        let env = Env::new(store);
        let a = env.session("mac").await;
        let b = env.session("linux").await;
        let on_branch = env.claimed(&a, false).await;
        let elsewhere = env.claimed(&b, false).await;
        env.svc
            .capture_workspace(&a, &ws("/w/axle", Some("feat/x")))
            .await
            .unwrap();
        env.svc
            .capture_workspace(&b, &ws("/w/axle", Some("feat/x")))
            .await
            .unwrap();
        let (h1, h2) = ("a".repeat(40), "c".repeat(40));

        // Another branch: nothing recorded.
        let none = env
            .svc
            .record_check(
                &a,
                "feat/y",
                &check_report(&h1, Status::Pass, None),
                &[],
                false,
            )
            .await
            .unwrap();
        assert!(none.is_empty());

        // A blocking result, then an override at the same head: the newest one is read.
        let got = env
            .svc
            .record_check(
                &a,
                "feat/x",
                &check_report(&h1, Status::Block, None),
                &[],
                false,
            )
            .await
            .unwrap();
        assert_eq!(
            got.iter().map(|t| t.id).collect::<Vec<_>>(),
            vec![on_branch.id]
        );
        let first = env.store.latest_check(on_branch.id, &h1).await.unwrap();
        assert_eq!(
            first.as_ref().unwrap().payload.as_ref().unwrap()["passed"],
            false
        );
        env.clock.advance(Duration::seconds(1));
        for _ in 0..2 {
            env.svc
                .record_check(
                    &a,
                    "feat/x",
                    &check_report(&h1.to_uppercase(), Status::Override, Some("docs only")),
                    &[],
                    false,
                )
                .await
                .unwrap();
        }
        let last = env
            .store
            .latest_check(on_branch.id, &h1)
            .await
            .unwrap()
            .expect("recorded");
        assert_eq!(last.kind, TaskEventKind::Checked);
        assert_eq!(last.actor, Actor::Agent(a.agent.id, a.session.id));
        let p = last.payload.unwrap();
        assert_eq!(p["passed"], true);
        assert_eq!(p["reasons"], json!({"docs": "docs only"}));
        // Each run carries its own id, shared by every task it is recorded on.
        assert!(p["run_id"].is_string());
        assert_ne!(
            p["run_id"],
            first.unwrap().payload.unwrap()["run_id"],
            "a new run, a new id"
        );
        // The reason became one thread note, however often it was posted.
        let notes: Vec<_> = env
            .store
            .task_thread(on_branch.id)
            .await
            .unwrap()
            .into_iter()
            .filter(|m| m.body.contains("docs only"))
            .collect();
        assert_eq!(notes.len(), 1);

        // A passing run on uncommitted changes is recorded, but does not pass the head.
        env.clock.advance(Duration::seconds(1));
        env.svc
            .record_check(
                &a,
                "feat/x",
                &check_report(&h1, Status::Pass, None),
                &[],
                true,
            )
            .await
            .unwrap();
        let dirty = env
            .store
            .latest_check(on_branch.id, &h1)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(dirty.payload.as_ref().unwrap()["passed"], false);
        assert_eq!(dirty.payload.as_ref().unwrap()["dirty"], true);

        // Another head has none; another session's task got nothing.
        assert!(
            env.store
                .latest_check(on_branch.id, &h2)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            env.store
                .latest_check(elsewhere.id, &h1)
                .await
                .unwrap()
                .is_none()
        );

        // A bad head is refused.
        assert!(matches!(
            env.svc
                .record_check(
                    &a,
                    "feat/x",
                    &check_report("abc", Status::Pass, None),
                    &[],
                    false
                )
                .await,
            Err(TaskError::InvalidField { .. })
        ));
    }
);

store_matrix!(
    a_push_recorded_while_completing_under_block_refuses_the_completion,
    |store: Arc<dyn Store>| async move {
        use axle::check::Status;
        let paused = common::pausing_store::PausingStore::new(store);
        let env = Env::new(paused.clone());
        let a = env.session("mac").await;
        let t = env.claimed(&a, false).await;
        env.svc
            .capture_workspace(&a, &ws("/w/g", Some("feat/g")))
            .await
            .unwrap();
        let (h1, h2) = ("a".repeat(40), "c".repeat(40));
        let push = |head: String| {
            let (svc, a) = (env.svc.clone(), a.clone());
            async move {
                svc.record_push(&a, "/w/g", "feat/g", &head, false, false, None, None)
                    .await
                    .unwrap()
            }
        };
        let check = |head: String| {
            let (svc, a) = (env.svc.clone(), a.clone());
            async move {
                svc.record_check(
                    &a,
                    "feat/g",
                    &check_report(&head, Status::Pass, None),
                    &[],
                    false,
                )
                .await
                .unwrap()
            }
        };
        assert_eq!(push(h1.clone()).await, vec![t.id]);
        check(h1.clone()).await;
        axle::service::settings::set(
            &*env.store,
            env.clock.now(),
            axle::settings::SettingScope::Project(project_of(&a)),
            "guardrails.enforce",
            &json!("block"),
        )
        .await
        .unwrap();
        let complete = || {
            let (svc, a, id) = (env.svc.clone(), a.clone(), t.id);
            async move {
                svc.complete(
                    &a,
                    id,
                    Completion {
                        summary: "done".into(),
                        ..Completion::default()
                    },
                )
                .await
            }
        };

        // The gate approved h1; h2 is pushed before the completion's write: refused.
        let mut hold = paused.pause_at("complete_task");
        let racing = tokio::spawn(complete());
        hold.reached().await;
        env.clock.advance(Duration::seconds(1));
        assert_eq!(push(h2.clone()).await, vec![t.id]);
        hold.resume();
        assert!(matches!(racing.await.unwrap(), Err(TaskError::PushChanged)));
        let still = env.store.get_task(t.id).await.unwrap().unwrap();
        assert_eq!(still.status, TaskStatus::Claimed);

        // Once h2 is checked, it completes.
        check(h2).await;
        let done = complete().await.unwrap();
        assert_eq!(done.status, TaskStatus::Done);
    }
);
