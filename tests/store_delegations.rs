//! Delegations: dispatches and their task link, launch reports paired by call id, subagent
//! activity attached and bumped, `quiet` at read time, `lost` after a resume (and
//! revived by activity), and the rows following a folded agent and project.

use crate::common;

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::domain::{Adoption, Eligibility, ProjectId, SessionId, Task, short_id};
use axle::service::delegations::task_hints;
use axle::service::delegations::{DelegationService, HookActivity, HookEvent};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{Caller, ClaimOutcome, Completion, NewTask, TaskService};
use axle::store::{
    Delegation, DelegationActivity, DelegationDispatch, DelegationLaunch, DelegationQuery,
    DelegationStatus, Store, TaskHint,
};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-11-29 9:00 UTC);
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

    async fn claimed(&self, by: &Resolved) -> Task {
        let t = self
            .svc
            .create(
                Caller::Agent(by),
                NewTask {
                    project_id: project_of(by),
                    title: "track delegations".into(),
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

    /// A PreToolUse dispatch from `by` (with `launch`: its PostToolUse).
    async fn dispatch(
        &self,
        by: &Resolved,
        call: Option<&str>,
        brief: &str,
        subagent_type: Option<&str>,
        launch: Option<DelegationLaunch<'_>>,
    ) -> Delegation {
        let hints = task_hints(brief);
        self.store
            .record_delegation(&DelegationDispatch {
                session: by.session.id,
                agent: by.agent.id,
                project: by.project.as_ref().map(|p| p.id),
                call_id: call,
                description: "review the store",
                brief,
                model: Some("opus"),
                subagent_type,
                isolation: Some("worktree"),
                task_hints: &hints,
                launch,
                now: self.clock.now(),
            })
            .await
            .unwrap()
    }

    async fn activity(
        &self,
        by: &Resolved,
        agent: &str,
        agent_type: Option<&str>,
        tool: Option<&str>,
        finish: bool,
    ) -> Option<Delegation> {
        self.report(by, agent, agent_type, tool, false, finish)
            .await
    }

    /// A SubagentStart: the subagent started, or was resumed with new work.
    async fn start(&self, by: &Resolved, agent: &str) -> Option<Delegation> {
        self.report(by, agent, None, None, true, false).await
    }

    async fn report(
        &self,
        by: &Resolved,
        agent: &str,
        agent_type: Option<&str>,
        tool: Option<&str>,
        start: bool,
        finish: bool,
    ) -> Option<Delegation> {
        self.store
            .delegation_activity(&DelegationActivity {
                session: by.session.id,
                harness_agent_id: agent,
                agent_type,
                tool,
                start,
                finish,
                reopen: false,
                output_path: None,
                now: self.clock.now(),
            })
            .await
            .unwrap()
    }

    async fn of_session(&self, by: &Resolved) -> Vec<Delegation> {
        self.store
            .list_delegations(
                &DelegationQuery {
                    session: Some(by.session.id),
                    task: None,
                    ..DelegationQuery::default()
                },
                self.clock.now(),
            )
            .await
            .unwrap()
    }
}

fn project_of(r: &Resolved) -> ProjectId {
    r.project.as_ref().expect("has a project").id
}

store_matrix!(
    store_delegations_agent_task_nesting_defaults_to_four_and_owner_can_raise_it,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let by = env.session("nesting-agent").await;
        let project = project_of(&by);
        let mut parent = env.claimed(&by).await;
        for depth in 1..=4 {
            let child = env
                .svc
                .create(
                    Caller::Agent(&by),
                    NewTask {
                        project_id: project,
                        parent_id: Some(parent.id),
                        title: format!("depth {depth}"),
                        requires_plan: Some(false),
                        ..NewTask::default()
                    },
                )
                .await
                .unwrap();
            parent = match env.svc.claim(&by, child.id).await.unwrap() {
                ClaimOutcome::Claimed(task) => task,
                other => panic!("expected claimed child, got {other:?}"),
            };
        }

        let over = env
            .svc
            .create(
                Caller::Agent(&by),
                NewTask {
                    project_id: project,
                    parent_id: Some(parent.id),
                    title: "depth 5".into(),
                    requires_plan: Some(false),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(
            over,
            axle::service::tasks::TaskError::TaskNestingLimit(4)
        ));

        axle::service::settings::set(
            &*env.store,
            env.clock.now(),
            axle::settings::SettingScope::User,
            "work.task_nesting_limit",
            &serde_json::json!(5),
        )
        .await
        .unwrap();
        env.svc
            .create(
                Caller::Agent(&by),
                NewTask {
                    project_id: project,
                    parent_id: Some(parent.id),
                    title: "depth 5 after owner default".into(),
                    requires_plan: Some(false),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();

        axle::service::settings::set(
            &*env.store,
            env.clock.now(),
            axle::settings::SettingScope::Project(project),
            "work.task_nesting_limit",
            &serde_json::json!(5),
        )
        .await
        .unwrap();
        env.svc
            .create(
                Caller::Agent(&by),
                NewTask {
                    project_id: project,
                    parent_id: Some(parent.id),
                    title: "depth 5 after owner setting".into(),
                    requires_plan: Some(false),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
    }
);

store_matrix!(
    store_delegations_agent_task_nesting_uses_applied_repo_config,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let by = env.session("nesting-config-agent").await;
        let project = project_of(&by);
        let mut parent = env.claimed(&by).await;
        for depth in 1..=4 {
            let child = env
                .svc
                .create(
                    Caller::Agent(&by),
                    NewTask {
                        project_id: project,
                        parent_id: Some(parent.id),
                        title: format!("depth {depth}"),
                        requires_plan: Some(false),
                        ..NewTask::default()
                    },
                )
                .await
                .unwrap();
            parent = match env.svc.claim(&by, child.id).await.unwrap() {
                ClaimOutcome::Claimed(task) => task,
                other => panic!("expected claimed child, got {other:?}"),
            };
        }
        env.store
            .put_config_snapshot(&axle::store::ConfigSnapshotWrite {
                id: uuid::Uuid::new_v4(),
                project_id: Some(project.as_uuid()),
                source_id: None,
                commit_sha: "config-head".into(),
                path: ".axle/config.toml".into(),
                blob_sha: None,
                parsed_json: Some(serde_json::json!({
                    "settings": { "work.task_nesting_limit": 5 }
                })),
                errors: serde_json::json!([]),
                state: "applied".into(),
                created_at: env.clock.now(),
            })
            .await
            .unwrap();

        env.svc
            .create(
                Caller::Agent(&by),
                NewTask {
                    project_id: project,
                    parent_id: Some(parent.id),
                    title: "depth 5 from repo config".into(),
                    requires_plan: Some(false),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
    }
);

store_matrix!(
    a_dispatch_links_the_task_its_brief_names_that_the_agent_owns,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session("mac").await;
        let b = env.session("linux").await;
        let t1 = env.claimed(&a).await;
        let t2 = env.claimed(&a).await;
        let theirs = env.claimed(&b).await;

        // The full id, a short id, and one the agent does not own (skipped).
        let d = env
            .dispatch(
                &a,
                Some("c1"),
                &format!("Work on {} please", t2.id),
                None,
                None,
            )
            .await;
        assert_eq!(d.task_id, Some(t2.id));
        let brief = format!("First {}, then {}.", theirs.id, short_id(t1.id));
        let d = env.dispatch(&a, Some("c2"), &brief, None, None).await;
        assert_eq!(d.task_id, Some(t1.id));
        assert_eq!(
            task_hints(&brief),
            vec![
                TaskHint::Full(theirs.id),
                TaskHint::Short(short_id(t1.id)[4..].to_string())
            ]
        );
        // Only someone else's task named, and two held: no link.
        let d = env
            .dispatch(&a, Some("c3"), &format!("see {}", theirs.id), None, None)
            .await;
        assert_eq!(d.task_id, None);
        // The stored fields.
        assert_eq!(d.status, DelegationStatus::Active);
        assert_eq!(d.description, "review the store");
        assert_eq!(d.model.as_deref(), Some("opus"));
        assert_eq!(d.isolation.as_deref(), Some("worktree"));
        assert_eq!(d.agent_id, a.agent.id);
        assert_eq!(d.project_id, Some(project_of(&a)));
        assert_eq!((d.created_at, d.last_activity_at), (T0, T0));
        assert_eq!(d.finished_at, None);
    }
);

store_matrix!(
    without_a_named_task_the_only_claimed_one_is_linked,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session("mac").await;
        let d = env
            .dispatch(&a, Some("c1"), "no ids here", None, None)
            .await;
        assert_eq!(d.task_id, None, "holds nothing");
        let t = env.claimed(&a).await;
        let d = env
            .dispatch(&a, Some("c2"), "no ids here", None, None)
            .await;
        assert_eq!(d.task_id, Some(t.id));
        let by_task = env
            .store
            .list_delegations(
                &DelegationQuery {
                    task: Some(t.id),
                    session: None,
                    ..DelegationQuery::default()
                },
                env.clock.now(),
            )
            .await
            .unwrap();
        assert_eq!(by_task, vec![d.clone()]);
        assert_eq!(env.of_session(&a).await.len(), 2);
        assert!(
            env.store
                .list_delegations(&DelegationQuery::default(), env.clock.now())
                .await
                .unwrap()
                .is_empty()
        );
    }
);

store_matrix!(
    a_launch_report_pairs_with_its_dispatch_by_call_id,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session("mac").await;
        let pre = env.dispatch(&a, Some("c1"), "brief", None, None).await;
        env.clock.advance(Duration::seconds(5));
        let launched = env
            .dispatch(
                &a,
                Some("c1"),
                "brief",
                None,
                Some(DelegationLaunch {
                    harness_agent_id: Some("ag-1"),
                    output_path: Some("/tmp/out/ag-1.output"),
                    completed: false,
                }),
            )
            .await;
        assert_eq!(launched.id, pre.id, "the same row");
        assert_eq!(launched.harness_agent_id.as_deref(), Some("ag-1"));
        assert_eq!(
            launched.output_path.as_deref(),
            Some("/tmp/out/ag-1.output")
        );
        assert_eq!(launched.status, DelegationStatus::Active);
        assert_eq!(launched.last_activity_at, T0 + Duration::seconds(5));

        // A foreground subagent: PostToolUse fires when it finished.
        env.dispatch(&a, Some("c2"), "brief", None, None).await;
        let done = env
            .dispatch(
                &a,
                Some("c2"),
                "brief",
                None,
                Some(DelegationLaunch {
                    harness_agent_id: Some("ag-2"),
                    output_path: None,
                    completed: true,
                }),
            )
            .await;
        assert_eq!(done.status, DelegationStatus::Done);
        assert_eq!(done.finished_at, Some(T0 + Duration::seconds(5)));

        // A launch whose dispatch report was lost creates the row.
        let late = env
            .dispatch(
                &a,
                Some("c3"),
                "brief",
                None,
                Some(DelegationLaunch {
                    harness_agent_id: Some("ag-3"),
                    output_path: None,
                    completed: false,
                }),
            )
            .await;
        assert_eq!(late.harness_agent_id.as_deref(), Some("ag-3"));
        // Without call ids, the launch completes the newest open dispatch of the same
        // description.
        let first = env.dispatch(&a, None, "brief", None, None).await;
        let second = env.dispatch(&a, None, "brief", None, None).await;
        let paired = env
            .dispatch(
                &a,
                None,
                "brief",
                None,
                Some(DelegationLaunch {
                    harness_agent_id: Some("ag-4"),
                    output_path: None,
                    completed: false,
                }),
            )
            .await;
        assert_eq!(paired.id, second.id);
        assert_ne!(paired.id, first.id);
        assert_eq!(env.of_session(&a).await.len(), 5);
    }
);

store_matrix!(
    subagent_activity_attaches_bumps_and_finishes,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session("mac").await;
        let other = env.session("linux").await;
        let explore = env
            .dispatch(&a, Some("c1"), "look", Some("Explore"), None)
            .await;
        let general = env.dispatch(&a, Some("c2"), "build", None, None).await;

        // SubagentStart (no tool): attached by type, oldest first.
        env.clock.advance(Duration::seconds(10));
        let got = env
            .activity(&a, "ag-g", Some("general-purpose"), None, false)
            .await
            .unwrap();
        assert_eq!(got.id, general.id);
        let got = env
            .activity(&a, "ag-e", Some("Explore"), None, false)
            .await
            .unwrap();
        assert_eq!(got.id, explore.id);
        // No open dispatch of that type, or another session's subagent: nothing attached.
        assert!(
            env.activity(&a, "ag-x", Some("Plan"), None, false)
                .await
                .is_none()
        );
        assert!(
            env.activity(&other, "ag-g", Some("general-purpose"), Some("Read"), false)
                .await
                .is_none()
        );

        // A tool event inside the subagent bumps its delegation.
        env.clock.advance(Duration::seconds(10));
        let got = env
            .activity(&a, "ag-g", Some("general-purpose"), Some("Bash"), false)
            .await
            .unwrap();
        assert_eq!(got.last_tool.as_deref(), Some("Bash"));
        assert_eq!(got.last_activity_at, T0 + Duration::seconds(20));
        // A later launch report keeps the attached id when it names the same subagent.
        let launched = env
            .dispatch(
                &a,
                Some("c2"),
                "build",
                None,
                Some(DelegationLaunch {
                    harness_agent_id: Some("ag-g"),
                    output_path: None,
                    completed: false,
                }),
            )
            .await;
        assert_eq!(launched.harness_agent_id.as_deref(), Some("ag-g"));

        // SubagentStop closes it; a later tool report for that id records the activity but
        // leaves it done.
        let done = env
            .activity(&a, "ag-g", Some("general-purpose"), None, true)
            .await
            .unwrap();
        assert_eq!(done.status, DelegationStatus::Done);
        assert_eq!(done.finished_at, Some(T0 + Duration::seconds(20)));
        assert_eq!(done.last_tool.as_deref(), Some("Bash"), "kept");
        env.clock.advance(Duration::seconds(10));
        let late = env
            .activity(&a, "ag-g", None, Some("Read"), false)
            .await
            .unwrap();
        assert_eq!(late.id, general.id);
        let rows = env.of_session(&a).await;
        let g = rows.iter().find(|d| d.id == general.id).unwrap();
        assert_eq!(g.status, DelegationStatus::Done);
        assert_eq!(g.finished_at, Some(T0 + Duration::seconds(20)));
        assert_eq!(g.last_tool.as_deref(), Some("Read"));
        assert_eq!(g.last_activity_at, T0 + Duration::seconds(30));
        // Without a type, the oldest open dispatch with no subagent id takes it.
        let third = env
            .dispatch(&a, Some("c3"), "more", Some("Plan"), None)
            .await;
        let got = env.activity(&a, "ag-p", None, Some("Read"), false).await;
        assert_eq!(got.unwrap().id, third.id);
    }
);

store_matrix!(
    quiet_is_computed_when_read,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session("mac").await;
        let d = env.dispatch(&a, Some("c1"), "brief", None, None).await;
        env.activity(&a, "ag-1", None, Some("Read"), false)
            .await
            .unwrap();
        env.clock
            .advance(Duration::minutes(5) - Duration::seconds(1));
        assert_eq!(env.of_session(&a).await[0].status, DelegationStatus::Active);
        env.clock.advance(Duration::seconds(1));
        assert_eq!(env.of_session(&a).await[0].status, DelegationStatus::Quiet);
        // Activity makes it active again.
        let back = env
            .activity(&a, "ag-1", None, Some("Edit"), false)
            .await
            .unwrap();
        assert_eq!((back.id, back.status), (d.id, DelegationStatus::Active));
        // A finished delegation never reads as quiet.
        env.activity(&a, "ag-1", None, None, true).await.unwrap();
        env.clock.advance(Duration::hours(1));
        assert_eq!(env.of_session(&a).await[0].status, DelegationStatus::Done);
    }
);

store_matrix!(
    compaction_keeps_delegations,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session("mac").await;
        let active = env
            .dispatch(&a, Some("c-compact"), "keep working", None, None)
            .await;

        let session_start = |source: &str| HookActivity {
            event: HookEvent::SessionStart,
            source: Some(source.into()),
            tool_name: None,
            tool_use_id: None,
            agent_id: None,
            agent_type: None,
            dispatch: None,
            launch: None,
            output_path: None,
        };
        DelegationService::record(&*env.store, &*env.clock, &a, &session_start("compact"))
            .await
            .unwrap();
        assert_eq!(
            env.of_session(&a).await[0].status,
            DelegationStatus::Active,
            "compaction preserves the in-process subagent"
        );

        DelegationService::record(&*env.store, &*env.clock, &a, &session_start("resume"))
            .await
            .unwrap();
        let rows = env.of_session(&a).await;
        assert_eq!(rows[0].status, DelegationStatus::Lost);
        assert_eq!(rows[0].id, active.id);
    }
);

store_matrix!(
    a_compaction_marks_open_delegations_lost_until_they_act,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session("mac").await;
        let other = env.session("linux").await;
        let running = env.dispatch(&a, Some("c1"), "brief", None, None).await;
        env.activity(&a, "ag-1", None, None, false).await.unwrap();
        let finished = env.dispatch(&a, Some("c2"), "brief", None, None).await;
        env.activity(&a, "ag-2", None, None, false).await.unwrap();
        env.activity(&a, "ag-2", None, None, true).await.unwrap();
        let theirs = env.dispatch(&other, Some("c1"), "brief", None, None).await;

        let n = env
            .store
            .mark_delegations_lost(a.session.id, env.clock.now())
            .await
            .unwrap();
        assert_eq!(n, 1);
        let status = |rows: &[Delegation], id| rows.iter().find(|d| d.id == id).unwrap().status;
        let rows = env.of_session(&a).await;
        assert_eq!(status(&rows, running.id), DelegationStatus::Lost);
        assert_eq!(status(&rows, finished.id), DelegationStatus::Done);
        assert_eq!(
            env.of_session(&other).await[0].status,
            DelegationStatus::Active,
            "{theirs:?}"
        );
        // Lost stays lost however long it waits; activity from the subagent revives it.
        env.clock.advance(Duration::hours(1));
        assert_eq!(
            status(&env.of_session(&a).await, running.id),
            DelegationStatus::Lost
        );
        let back = env
            .activity(&a, "ag-1", None, Some("Read"), false)
            .await
            .unwrap();
        assert_eq!(back.status, DelegationStatus::Active);
        // A lost one can still be finished.
        env.store
            .mark_delegations_lost(a.session.id, env.clock.now())
            .await
            .unwrap();
        let done = env.activity(&a, "ag-1", None, None, true).await.unwrap();
        assert_eq!(done.status, DelegationStatus::Done);
    }
);

store_matrix!(
    delegations_follow_a_folded_agent_and_project,
    |store: Arc<dyn Store>| async move {
        const FOLDER: &str = "0123456789abcdef";
        let env = Env::new(store);
        let local = env
            .session_in("local/mac/axl-saas", Some(FOLDER), "mac")
            .await;
        let local_project = project_of(&local);
        let t = env.claimed(&local).await;
        let before = env.dispatch(&local, Some("c1"), "brief", None, None).await;
        assert_eq!(before.task_id, Some(t.id));
        let survivor = env
            .session_in("github.com/acme/axle-saas", None, "mac")
            .await;
        env.session_in("github.com/acme/axle-saas", Some(FOLDER), "mac")
            .await;
        let out = IdentityService::adopt(&*env.store, &*env.clock, local_project)
            .await
            .unwrap();
        assert!(matches!(out, Adoption::Merged(_)), "{out:?}");
        let moved = &env.of_session(&local).await[0];
        assert_eq!(moved.agent_id, survivor.agent.id);
        assert_eq!(moved.project_id, Some(project_of(&survivor)));
        // A dispatch through the folded identity is stored as the survivor's, and still
        // links the task the (folded) agent holds.
        let after = env.dispatch(&local, Some("c2"), "brief", None, None).await;
        assert_eq!(after.agent_id, survivor.agent.id);
        assert_eq!(after.project_id, Some(project_of(&survivor)));
        assert_eq!(after.task_id, Some(t.id));
        let named = env
            .dispatch(&local, Some("c3"), &short_id(t.id), None, None)
            .await;
        assert_eq!(named.task_id, Some(t.id));
    }
);

store_matrix!(one_subagent_id_names_one_delegation, |store: Arc<
    dyn Store,
>| async move {
    let env = Arc::new(Env::new(store));
    let a = env.session("mac").await;
    let first = env.dispatch(&a, Some("c1"), "one", None, None).await;
    let second = env.dispatch(&a, Some("c2"), "two", None, None).await;
    // Many reports for the same new subagent at once: one attaches it, the rest bump
    // that row; no second dispatch is taken.
    let mut runs = Vec::new();
    for n in 0..8 {
        let (env, a) = (env.clone(), a.clone());
        runs.push(tokio::spawn(async move {
            let tool = format!("Tool{n}");
            env.activity(&a, "ag-1", None, Some(&tool), false)
                .await
                .map(|d| d.id)
        }));
    }
    for r in runs {
        assert_eq!(r.await.unwrap(), Some(first.id));
    }
    let carrying = |rows: &[Delegation]| {
        rows.iter()
            .filter(|d| d.harness_agent_id.as_deref() == Some("ag-1"))
            .map(|d| d.id)
            .collect::<Vec<_>>()
    };
    assert_eq!(carrying(&env.of_session(&a).await), vec![first.id]);

    // SubagentStart guessed wrong: the launch report of the second call names ag-1, so
    // the id moves to that row, and the first is free for its own subagent.
    let moved = env
        .dispatch(
            &a,
            Some("c2"),
            "two",
            None,
            Some(DelegationLaunch {
                harness_agent_id: Some("ag-1"),
                output_path: None,
                completed: false,
            }),
        )
        .await;
    assert_eq!(moved.id, second.id);
    let rows = env.of_session(&a).await;
    assert_eq!(carrying(&rows), vec![second.id]);
    let got = env.activity(&a, "ag-2", None, None, false).await.unwrap();
    assert_eq!(got.id, first.id);
});

store_matrix!(
    launch_reports_without_call_ids_pair_with_the_attached_row,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session("mac").await;
        let launch = |agent, completed| {
            Some(DelegationLaunch {
                harness_agent_id: Some(agent),
                output_path: None,
                completed,
            })
        };
        // Background: PreToolUse, SubagentStart, then the launch report, no tool-use ids.
        let pre = env.dispatch(&a, None, "brief", None, None).await;
        env.activity(&a, "ag-1", Some("general-purpose"), None, false)
            .await
            .unwrap();
        let post = env
            .dispatch(&a, None, "brief", None, launch("ag-1", false))
            .await;
        assert_eq!(post.id, pre.id);
        assert_eq!(post.status, DelegationStatus::Active);
        assert_eq!(env.of_session(&a).await.len(), 1);

        // Foreground: the subagent stops before its PostToolUse arrives.
        let pre = env.dispatch(&a, None, "brief", None, None).await;
        env.activity(&a, "ag-2", Some("general-purpose"), None, false)
            .await
            .unwrap();
        env.clock.advance(Duration::seconds(30));
        let stopped = env
            .activity(&a, "ag-2", Some("general-purpose"), None, true)
            .await
            .unwrap();
        assert_eq!(stopped.id, pre.id);
        env.clock.advance(Duration::seconds(1));
        let post = env
            .dispatch(&a, None, "brief", None, launch("ag-2", true))
            .await;
        assert_eq!(post.id, pre.id, "the done row, not a new one");
        assert_eq!(post.status, DelegationStatus::Done);
        assert_eq!(post.finished_at, Some(T0 + Duration::seconds(30)));
        assert_eq!(env.of_session(&a).await.len(), 2);

        // A launch with a call id whose dispatch report was lost also finds the attached row
        // and takes the call id.
        let pre = env.dispatch(&a, None, "other", None, None).await;
        env.activity(&a, "ag-3", None, None, false).await.unwrap();
        let post = env
            .dispatch(&a, Some("c9"), "other", None, launch("ag-3", false))
            .await;
        assert_eq!(post.id, pre.id);
        assert_eq!(post.call_id.as_deref(), Some("c9"));
        assert_eq!(env.of_session(&a).await.len(), 3);
    }
);

store_matrix!(
    a_corrected_guess_moves_the_done_state_with_the_subagent_id,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session("mac").await;
        // Two foreground dispatches of the same type; their subagents start out of order, so
        // SubagentStart gives the second one's id (ag-2) to the first row, and ag-1 to the
        // second.
        let first = env.dispatch(&a, Some("c1"), "one", None, None).await;
        let second = env.dispatch(&a, Some("c2"), "two", None, None).await;
        let got = env.activity(&a, "ag-2", None, None, false).await.unwrap();
        assert_eq!(got.id, first.id, "the guess");
        let got = env.activity(&a, "ag-1", None, None, false).await.unwrap();
        assert_eq!(got.id, second.id, "the guess");
        // ag-2 finishes first: its SubagentStop closes the wrongly guessed first row.
        env.clock.advance(Duration::seconds(30));
        let stopped = env.activity(&a, "ag-2", None, None, true).await.unwrap();
        assert_eq!(
            (stopped.id, stopped.status),
            (first.id, DelegationStatus::Done)
        );
        // Its foreground launch report (call c2, agentId ag-2) corrects the guess: the done
        // state moves with the id, and the first row is open again for its own subagent.
        env.clock.advance(Duration::seconds(1));
        let launch = |agent| {
            Some(DelegationLaunch {
                harness_agent_id: Some(agent),
                output_path: None,
                completed: true,
            })
        };
        let done = env
            .dispatch(&a, Some("c2"), "two", None, launch("ag-2"))
            .await;
        assert_eq!(done.id, second.id);
        assert_eq!(done.harness_agent_id.as_deref(), Some("ag-2"));
        assert_eq!(done.status, DelegationStatus::Done);
        assert_eq!(done.finished_at, Some(T0 + Duration::seconds(30)));
        let rows = env.of_session(&a).await;
        let one = rows.iter().find(|d| d.id == first.id).unwrap();
        assert_eq!(one.status, DelegationStatus::Active);
        assert_eq!(one.finished_at, None);
        assert_eq!(one.harness_agent_id, None);
        assert_eq!(one.call_id.as_deref(), Some("c1"), "its own pairing stays");
        // ag-1 lost its wrong row to ag-2; its next event attaches it to the open first row.
        let home = env
            .activity(&a, "ag-1", None, Some("Read"), false)
            .await
            .unwrap();
        assert_eq!(home.id, first.id);
        let back = env
            .dispatch(&a, Some("c1"), "one", None, launch("ag-1"))
            .await;
        assert_eq!(back.id, first.id);
        assert_eq!(back.harness_agent_id.as_deref(), Some("ag-1"));
        assert_eq!(back.status, DelegationStatus::Done);
        let rows = env.of_session(&a).await;
        let two = rows.iter().find(|d| d.id == second.id).unwrap();
        assert_eq!(two.harness_agent_id.as_deref(), Some("ag-2"));
        assert_eq!(two.status, DelegationStatus::Done);
    }
);

store_matrix!(
    reads_by_agent_newest_and_id_and_session_tools,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session("mac").await;
        let b = env.session("linux").await;
        let mut mine = Vec::new();
        for n in 0..4 {
            env.clock.advance(Duration::seconds(1));
            mine.push(
                env.dispatch(&a, Some(&format!("c{n}")), "x", None, None)
                    .await,
            );
        }
        let theirs = env.dispatch(&b, Some("c0"), "x", None, None).await;
        let list = |q: DelegationQuery| {
            let env = &env;
            async move {
                env.store
                    .list_delegations(&q, env.clock.now())
                    .await
                    .unwrap()
            }
        };
        let ids = |rows: Vec<Delegation>| rows.into_iter().map(|d| d.id).collect::<Vec<_>>();
        let by_agent = list(DelegationQuery {
            agent: Some(a.agent.id),
            ..DelegationQuery::default()
        })
        .await;
        assert_eq!(ids(by_agent), mine.iter().map(|d| d.id).collect::<Vec<_>>());
        // The newest two, still oldest first.
        let newest = list(DelegationQuery {
            agent: Some(a.agent.id),
            newest: Some(2),
            ..DelegationQuery::default()
        })
        .await;
        assert_eq!(ids(newest), vec![mine[2].id, mine[3].id]);
        // Filters combine.
        let none = list(DelegationQuery {
            agent: Some(a.agent.id),
            session: Some(b.session.id),
            ..DelegationQuery::default()
        })
        .await;
        assert!(none.is_empty());

        let got = env
            .store
            .get_delegation(theirs.id, env.clock.now())
            .await
            .unwrap();
        assert_eq!(got, Some(theirs.clone()));
        let missing = env
            .store
            .get_delegation(axle::domain::DelegationId::new(), env.clock.now())
            .await
            .unwrap();
        assert_eq!(missing, None);
        // Read later: the status is computed for the read's time.
        env.clock.advance(Duration::minutes(10));
        let later = env
            .store
            .get_delegation(theirs.id, env.clock.now())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(later.status, DelegationStatus::Quiet);

        // The last tool per session: replaced by a newer report, never by an older one.
        let t1 = env.clock.now();
        env.store
            .record_session_tool(a.session.id, "Bash", t1)
            .await
            .unwrap();
        env.store
            .record_session_tool(a.session.id, "Edit", t1 + Duration::seconds(5))
            .await
            .unwrap();
        env.store
            .record_session_tool(a.session.id, "Read", t1 + Duration::seconds(1))
            .await
            .unwrap();
        let tools = env
            .store
            .session_tools(&[a.session.id, b.session.id])
            .await
            .unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].session, a.session.id);
        assert_eq!(tools[0].tool, "Edit");
        assert_eq!(tools[0].at, t1 + Duration::seconds(5));
        assert!(env.store.session_tools(&[]).await.unwrap().is_empty());
    }
);

store_matrix!(
    open_delegations_and_release,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session("mac").await;
        let b = env.session("linux").await;
        let one = env.dispatch(&a, Some("c1"), "x", None, None).await;
        let two = env.dispatch(&b, Some("c1"), "x", None, None).await;
        let done = env.dispatch(&a, Some("c2"), "x", None, None).await;
        env.activity(&a, "ag-1", None, None, false).await.unwrap();
        env.activity(&a, "ag-2", None, None, false).await.unwrap();
        env.activity(&a, "ag-2", None, None, true).await.unwrap();
        let lost = env.dispatch(&a, Some("c3"), "x", None, None).await;
        env.store
            .release_delegation(lost.id, env.clock.now())
            .await
            .unwrap()
            .unwrap();

        // Every session's open ones, oldest first; done and lost are not open.
        env.clock.advance(Duration::minutes(10));
        let open = env.store.open_delegations(env.clock.now()).await.unwrap();
        assert_eq!(
            open.iter().map(|d| d.id).collect::<Vec<_>>(),
            vec![one.id, two.id]
        );
        assert_eq!(
            open[0].status,
            DelegationStatus::Quiet,
            "status as of the read"
        );
        let _ = done;

        // Release marks an open one lost, once.
        let released = env
            .store
            .release_delegation(one.id, env.clock.now())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(released.status, DelegationStatus::Lost);
        assert!(
            env.store
                .release_delegation(one.id, env.clock.now())
                .await
                .unwrap()
                .is_none()
        );
    }
);

store_matrix!(
    a_finished_delegation_stays_done_under_late_reports,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session("mac").await;
        let d = env.dispatch(&a, Some("c1"), "brief", None, None).await;
        env.start(&a, "ag-1").await.unwrap();
        env.clock.advance(Duration::seconds(10));
        let stopped = env.activity(&a, "ag-1", None, None, true).await.unwrap();
        assert_eq!(stopped.status, DelegationStatus::Done);
        // The PostToolUse of its last tool lands after SubagentStop: recorded, still done,
        // and its finish time is the stop's.
        env.clock.advance(Duration::seconds(1));
        for (tool, finish) in [("Bash", false), ("SubagentHandback", true)] {
            let late = env
                .activity(&a, "ag-1", None, Some(tool), finish)
                .await
                .unwrap();
            assert_eq!((late.id, late.status), (d.id, DelegationStatus::Done));
            assert_eq!(late.last_tool.as_deref(), Some(tool));
            assert_eq!(late.finished_at, Some(T0 + Duration::seconds(10)));
        }
        // Its launch report, arriving last, keeps it done too.
        let launched = env
            .dispatch(
                &a,
                Some("c1"),
                "brief",
                None,
                Some(DelegationLaunch {
                    harness_agent_id: Some("ag-1"),
                    output_path: None,
                    completed: false,
                }),
            )
            .await;
        assert_eq!(launched.status, DelegationStatus::Done);
        // A lost one is still revived by activity.
        let other = env.dispatch(&a, Some("c2"), "brief", None, None).await;
        env.activity(&a, "ag-2", None, None, false).await.unwrap();
        env.store
            .mark_delegations_lost(a.session.id, env.clock.now())
            .await
            .unwrap();
        let back = env
            .activity(&a, "ag-2", None, Some("Read"), false)
            .await
            .unwrap();
        assert_eq!((back.id, back.status), (other.id, DelegationStatus::Active));
    }
);

store_matrix!(
    a_resumed_subagent_reopens_until_it_hands_back,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session("mac").await;
        let t = env.claimed(&a).await;
        let d = env.dispatch(&a, Some("c1"), "no ids", None, None).await;
        assert_eq!(d.task_id, Some(t.id));
        env.start(&a, "ag-1").await.unwrap();
        // It stops while it waits on background work.
        env.clock.advance(Duration::seconds(10));
        env.activity(&a, "ag-1", None, None, true).await.unwrap();
        // It is resumed: SubagentStart opens the delegation again, clearing its finish time.
        // SubagentStart carries no brief, so the task link stays.
        env.clock.advance(Duration::minutes(1));
        let resumed = env.start(&a, "ag-1").await.unwrap();
        assert_eq!(
            (resumed.id, resumed.status),
            (d.id, DelegationStatus::Active)
        );
        assert_eq!(resumed.finished_at, None);
        assert_eq!(resumed.task_id, Some(t.id));
        env.clock.advance(Duration::seconds(5));
        let working = env
            .activity(&a, "ag-1", None, Some("Edit"), false)
            .await
            .unwrap();
        assert_eq!(working.status, DelegationStatus::Active);
        // It hands back with no second SubagentStop: the handback's PostToolUse ends it.
        env.clock.advance(Duration::seconds(5));
        let handed = env
            .activity(&a, "ag-1", None, Some("SubagentHandback"), true)
            .await
            .unwrap();
        assert_eq!(handed.status, DelegationStatus::Done);
        assert_eq!(handed.finished_at, Some(T0 + Duration::seconds(80)));
        assert_eq!(handed.last_tool.as_deref(), Some("SubagentHandback"));
        assert_eq!(env.of_session(&a).await.len(), 1);
    }
);

store_matrix!(
    a_guessed_row_closed_by_its_task_keeps_the_real_dispatch_open,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session("mac").await;
        let t1 = env.claimed(&a).await;
        let t2 = env.claimed(&a).await;
        let first = env
            .dispatch(&a, Some("c1"), &short_id(t1.id), None, None)
            .await;
        let second = env
            .dispatch(&a, Some("c2"), &short_id(t2.id), None, None)
            .await;
        assert_eq!((first.task_id, second.task_id), (Some(t1.id), Some(t2.id)));
        // The subagents start out of order: ag-2 (the second dispatch's) is guessed onto the
        // first row.
        let got = env.activity(&a, "ag-2", None, None, false).await.unwrap();
        assert_eq!(got.id, first.id, "the guess");
        // The first task completes: its delegation (carrying ag-2 by guess) closes with it.
        env.clock.advance(Duration::seconds(10));
        env.svc
            .complete(
                &a,
                t1.id,
                Completion {
                    summary: "shipped".into(),
                    ..Completion::default()
                },
            )
            .await
            .unwrap();
        let rows = env.of_session(&a).await;
        let one = rows.iter().find(|d| d.id == first.id).unwrap();
        assert_eq!(one.status, DelegationStatus::Done);
        // The second dispatch's background launch report names ag-2: the id moves, but the
        // task's close stays with the first row, and the running subagent stays open.
        env.clock.advance(Duration::seconds(1));
        let launched = env
            .dispatch(
                &a,
                Some("c2"),
                &short_id(t2.id),
                None,
                Some(DelegationLaunch {
                    harness_agent_id: Some("ag-2"),
                    output_path: Some("/tmp/ag-2.output"),
                    completed: false,
                }),
            )
            .await;
        assert_eq!(launched.id, second.id);
        assert_eq!(launched.harness_agent_id.as_deref(), Some("ag-2"));
        assert_eq!(launched.status, DelegationStatus::Active);
        assert_eq!(launched.finished_at, None);
        let rows = env.of_session(&a).await;
        let one = rows.iter().find(|d| d.id == first.id).unwrap();
        assert_eq!(one.status, DelegationStatus::Done);
        assert_eq!(one.task_id, Some(t1.id));
        assert_eq!(one.harness_agent_id, None);
        assert_eq!(one.finished_at, Some(T0 + Duration::seconds(10)));
        // It can still go quiet and stall.
        env.clock.advance(Duration::minutes(31));
        let open = env.store.open_delegations(env.clock.now()).await.unwrap();
        assert_eq!(
            open.iter().map(|d| (d.id, d.status)).collect::<Vec<_>>(),
            vec![(second.id, DelegationStatus::Quiet)]
        );
        // Its own SubagentStop still finishes it.
        let done = env.activity(&a, "ag-2", None, None, true).await.unwrap();
        assert_eq!((done.id, done.status), (second.id, DelegationStatus::Done));
    }
);

/// The `SubagentHandback` tool's name, as a subagent's hook reports it.
const HANDBACK: &str = "SubagentHandback";

store_matrix!(a_handback_as_the_last_tool_is_done, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let a = env.session("mac").await;
    let d = env.dispatch(&a, Some("c1"), "brief", None, None).await;
    env.activity(&a, "ag-1", None, Some("Read"), false)
        .await
        .unwrap();
    env.clock.advance(Duration::minutes(1));
    let handed_back = env.clock.now();
    // Its PreToolUse: no stop and no PostToolUse follow (a compaction dropped them).
    let row = env
        .activity(&a, "ag-1", None, Some(HANDBACK), false)
        .await
        .unwrap();
    assert_eq!((row.id, row.status), (d.id, DelegationStatus::Done));
    assert_eq!(row.finished_at, Some(handed_back));
    // Not quiet later, not lost after a compaction, not a stall.
    env.clock.advance(Duration::hours(1));
    assert_eq!(env.of_session(&a).await[0].status, DelegationStatus::Done);
    assert_eq!(
        env.store
            .mark_delegations_lost(a.session.id, env.clock.now())
            .await
            .unwrap(),
        0
    );
    assert_eq!(env.of_session(&a).await[0].status, DelegationStatus::Done);
    assert!(
        env.store
            .open_delegations(env.clock.now())
            .await
            .unwrap()
            .is_empty()
    );
});

store_matrix_raw!(
    the_migration_settles_rows_left_open_after_a_handback,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        let env = Env::new(store);
        let a = env.session("mac").await;
        let active = env.dispatch(&a, Some("c1"), "brief", None, None).await;
        env.activity(&a, "ag-1", None, Some("Read"), false)
            .await
            .unwrap();
        let lost = env.dispatch(&a, Some("c2"), "brief", None, None).await;
        env.activity(&a, "ag-2", None, Some("Read"), false)
            .await
            .unwrap();
        let running = env.dispatch(&a, Some("c3"), "brief", None, None).await;
        env.activity(&a, "ag-3", None, Some("Read"), false)
            .await
            .unwrap();
        let at = env.clock.now();
        // Rows recorded before the rule: the handback was their last tool, the stop never
        // came, and one was then marked lost.
        for (id, status) in [(active.id, "active"), (lost.id, "lost")] {
            raw.execute(&format!(
                "UPDATE delegations SET last_tool = '{HANDBACK}', status = '{status}' \
                 WHERE id = '{id}'"
            ))
            .await;
        }
        let sql = match &raw {
            common::RawDb::Sqlite(_) => {
                include_str!("../migrations/sqlite/202612011834_handback_done.sql")
            }
            #[cfg(feature = "pg-tests")]
            common::RawDb::Postgres(_) => {
                include_str!("../migrations/postgres/202612011834_handback_done.sql")
            }
        };
        raw.execute(sql).await;

        env.clock.advance(Duration::hours(1));
        let rows = env.of_session(&a).await;
        let find = |id| rows.iter().find(|d| d.id == id).unwrap().clone();
        for id in [active.id, lost.id] {
            let d = find(id);
            assert_eq!(d.status, DelegationStatus::Done, "{id}");
            assert_eq!(d.finished_at, Some(at), "{id}");
        }
        assert_eq!(find(running.id).status, DelegationStatus::Quiet);
        let open: Vec<_> = env
            .store
            .open_delegations(env.clock.now())
            .await
            .unwrap()
            .into_iter()
            .map(|d| d.id)
            .collect();
        assert_eq!(open, vec![running.id], "only the running one can stall");
        assert!(
            env.store
                .release_delegation(active.id, env.clock.now())
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            raw.count(&format!(
                "SELECT COUNT(*) FROM delegations WHERE finished_by = 'subagent' \
                 AND id IN ('{}', '{}')",
                active.id, lost.id
            ))
            .await,
            2
        );
    }
);

store_matrix!(
    a_resumed_subagent_after_a_handback_is_open_again,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session("mac").await;
        let d = env.dispatch(&a, Some("c1"), "brief", None, None).await;
        env.activity(&a, "ag-1", None, Some("Read"), false)
            .await
            .unwrap();
        let done = env
            .activity(&a, "ag-1", None, Some(HANDBACK), false)
            .await
            .unwrap();
        assert_eq!(done.status, DelegationStatus::Done);
        // Resumed with new work: open again, and it can go quiet and stall.
        let back = env.start(&a, "ag-1").await.unwrap();
        assert_eq!((back.id, back.status), (d.id, DelegationStatus::Active));
        env.clock.advance(Duration::minutes(10));
        assert_eq!(env.of_session(&a).await[0].status, DelegationStatus::Quiet);
        let open: Vec<_> = env
            .store
            .open_delegations(env.clock.now())
            .await
            .unwrap()
            .into_iter()
            .map(|o| o.id)
            .collect();
        assert_eq!(open, vec![d.id]);
        // A compaction now loses it; a second handback finishes it again.
        env.store
            .mark_delegations_lost(a.session.id, env.clock.now())
            .await
            .unwrap();
        assert_eq!(env.of_session(&a).await[0].status, DelegationStatus::Lost);
        let again = env
            .activity(&a, "ag-1", None, Some(HANDBACK), false)
            .await
            .unwrap();
        assert_eq!(again.status, DelegationStatus::Done);
    }
);

store_matrix!(
    a_handback_moved_off_a_wrong_guess_leaves_that_row_open,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session("mac").await;
        let guessed = env.dispatch(&a, Some("c1"), "one", None, None).await;
        let actual = env.dispatch(&a, Some("c2"), "two", None, None).await;
        // SubagentStart attaches ag-1 to the oldest dispatch (a wrong guess), and the
        // subagent hands back before the launch report arrives.
        assert_eq!(env.start(&a, "ag-1").await.unwrap().id, guessed.id);
        let done = env
            .activity(&a, "ag-1", None, Some(HANDBACK), false)
            .await
            .unwrap();
        assert_eq!((done.id, done.status), (guessed.id, DelegationStatus::Done));
        // The second call's launch names ag-1: the finished run moves there.
        env.dispatch(
            &a,
            Some("c2"),
            "two",
            None,
            Some(DelegationLaunch {
                harness_agent_id: Some("ag-1"),
                output_path: None,
                completed: false,
            }),
        )
        .await;
        let rows = env.of_session(&a).await;
        let find = |id| rows.iter().find(|d| d.id == id).unwrap().clone();
        assert_eq!(find(actual.id).status, DelegationStatus::Done);
        let open = find(guessed.id);
        assert_eq!(open.status, DelegationStatus::Active);
        assert_eq!(open.last_tool, None, "the handback was the other run's");
        // Its own subagent never reports: it goes quiet and can stall.
        env.clock.advance(Duration::minutes(10));
        let open: Vec<_> = env
            .store
            .open_delegations(env.clock.now())
            .await
            .unwrap()
            .into_iter()
            .map(|d| (d.id, d.status))
            .collect();
        assert_eq!(open, vec![(guessed.id, DelegationStatus::Quiet)]);
        // And a compaction loses it rather than finishing it.
        env.store
            .mark_delegations_lost(a.session.id, env.clock.now())
            .await
            .unwrap();
        let rows = env.of_session(&a).await;
        assert_eq!(
            rows.iter().find(|d| d.id == guessed.id).unwrap().status,
            DelegationStatus::Lost
        );
    }
);

store_matrix!(
    codex_child_work_reopens_a_stopped_delegation_and_keeps_its_transcript,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session("mac").await;
        let report = |agent: &'static str,
                      tool: Option<&'static str>,
                      start: bool,
                      reopen: bool,
                      finish: bool,
                      output_path: Option<&'static str>| {
            let (store, now, session) = (env.store.clone(), env.clock.now(), a.session.id);
            async move {
                store
                    .delegation_activity(&DelegationActivity {
                        session,
                        harness_agent_id: agent,
                        agent_type: Some("default"),
                        tool,
                        start,
                        reopen,
                        finish,
                        output_path,
                        now,
                    })
                    .await
                    .unwrap()
                    .unwrap()
            }
        };
        // spawn_agent (type `default`), SubagentStart links the child thread.
        env.dispatch(&a, Some("call_1"), "build it", Some("default"), None)
            .await;
        let d = report("thr_child", None, true, false, false, None).await;
        assert_eq!(d.harness_agent_id.as_deref(), Some("thr_child"));
        assert_eq!(d.output_path, None);
        // SubagentStop records the transcript and closes it.
        env.clock.advance(Duration::minutes(1));
        let d = report(
            "thr_child",
            None,
            false,
            false,
            true,
            Some("/tmp/child.jsonl"),
        )
        .await;
        assert_eq!(d.status, DelegationStatus::Done);
        assert_eq!(d.output_path.as_deref(), Some("/tmp/child.jsonl"));
        // A late report without `reopen` (Claude Code's rule) leaves it done.
        let d = report("thr_child", Some("Bash"), false, false, false, None).await;
        assert_eq!(d.status, DelegationStatus::Done);
        // followup_task: no SubagentStart, but the child's own tool call reopens it; the
        // transcript stays.
        env.clock.advance(Duration::minutes(1));
        let d = report("thr_child", Some("Bash"), false, true, false, None).await;
        assert_eq!(d.status, DelegationStatus::Active);
        assert_eq!(d.finished_at, None);
        assert_eq!(d.last_tool.as_deref(), Some("Bash"));
        assert_eq!(d.output_path.as_deref(), Some("/tmp/child.jsonl"));
        // Its next stop closes it again, with the newer transcript.
        let d = report(
            "thr_child",
            None,
            false,
            false,
            true,
            Some("/tmp/child-2.jsonl"),
        )
        .await;
        assert_eq!(d.status, DelegationStatus::Done);
        assert_eq!(d.output_path.as_deref(), Some("/tmp/child-2.jsonl"));
        assert_eq!(env.of_session(&a).await.len(), 1);
    }
);
