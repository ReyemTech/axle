//! Stalled work (delegations step 3): delegations and claimed tasks with no activity for
//! their project's `work.stall_minutes`, computed when read; dismissals that last until new
//! activity; Release and Re-dispatch.

#[macro_use]
mod common;

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::config::ServerConfig;
use axle::domain::{Address, MessageKind, PrState, SessionId, Task, TaskStatus};
use axle::http::AppState;
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::messages::NewMessage;
use axle::service::settings;
use axle::service::stalls::{Stall, redispatch, release, stalls};
use axle::service::tasks::{Caller, ClaimOutcome, Completion, NewTask};
use axle::settings::SettingScope;
use axle::store::{
    Delegation, DelegationActivity, DelegationDispatch, DelegationStatus, PrSnapshot, StallKind,
    Store,
};
use serde_json::json;
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-11-29 9:00 UTC);
const PROJECT: &str = "github.com/reyemtech/axle";
const OTHER: &str = "github.com/reyemtech/other";

struct Env {
    state: AppState,
    clock: Arc<TestClock>,
}

impl Env {
    fn new(store: Arc<dyn Store>) -> Self {
        let clock = Arc::new(TestClock::new(T0));
        let config = ServerConfig::from_lookup(|k| match k {
            "DATABASE_URL" => Some("sqlite::memory:".into()),
            "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
            _ => None,
        })
        .unwrap();
        Self {
            state: AppState::new(store, clock.clone(), config),
            clock,
        }
    }

    fn store(&self) -> &dyn Store {
        &*self.state.store
    }

    async fn session(&self, key: &str) -> Resolved {
        IdentityService::resolve(
            self.store(),
            &*self.clock,
            IdentityInput {
                project_key: Some(key.into()),
                folder: None,
                host: "mac".into(),
                harness: "claude-code".into(),
                session: SessionId::new(),
                token: common::token(self.store()).await,
            },
        )
        .await
        .unwrap()
    }

    async fn claimed(&self, by: &Resolved) -> Task {
        let t = self
            .state
            .tasks
            .create(
                Caller::Agent(by),
                NewTask {
                    project_id: by.project.as_ref().unwrap().id,
                    title: "rotate keys".into(),
                    requires_plan: Some(false),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        match self.state.tasks.claim(by, t.id).await.unwrap() {
            ClaimOutcome::Claimed(t) => t,
            other => panic!("{other:?}"),
        }
    }

    async fn dispatch(&self, by: &Resolved, call: &str) -> Delegation {
        self.store()
            .record_delegation(&DelegationDispatch {
                session: by.session.id,
                agent: by.agent.id,
                project: by.project.as_ref().map(|p| p.id),
                call_id: Some(call),
                description: "review",
                brief: "go",
                model: None,
                subagent_type: Some("Explore"),
                isolation: None,
                task_hints: &[],
                launch: None,
                now: self.clock.now(),
            })
            .await
            .unwrap()
    }

    async fn act(&self, by: &Resolved, agent: &str) {
        self.store()
            .delegation_activity(&DelegationActivity {
                session: by.session.id,
                harness_agent_id: agent,
                agent_type: None,
                tool: Some("Read"),
                start: false,
                finish: false,
                reopen: false,
                output_path: None,
                now: self.clock.now(),
            })
            .await
            .unwrap()
            .unwrap();
    }

    async fn stalls(&self) -> Vec<Stall> {
        let all = settings::all_effective(self.store()).await.unwrap();
        stalls(self.store(), &all, self.clock.now()).await.unwrap()
    }

    async fn stall_minutes(&self, scope: SettingScope, minutes: i64) {
        settings::set(
            self.store(),
            self.clock.now(),
            scope,
            "work.stall_minutes",
            &json!(minutes),
        )
        .await
        .unwrap();
    }

    /// Advances the clock and keeps `keep`'s session alive (an MCP call or hook event).
    async fn wait(&self, minutes: i64, keep: &[&Resolved]) {
        self.clock.advance(Duration::minutes(minutes));
        for s in keep {
            self.store()
                .touch_tool_call(s.session.id, self.clock.now())
                .await
                .unwrap();
        }
    }
}

fn kinds(stalls: &[Stall]) -> Vec<(StallKind, uuid::Uuid)> {
    stalls.iter().map(|s| (s.kind, s.id)).collect()
}

store_matrix!(
    a_quiet_delegation_stalls_after_its_projects_minutes,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session(PROJECT).await;
        let b = env.session(OTHER).await;
        let mine = env.dispatch(&a, "c1").await;
        env.act(&a, "ag-1").await;
        let theirs = env.dispatch(&b, "c1").await;
        env.act(&b, "ag-2").await;
        // The other project stalls sooner.
        env.stall_minutes(SettingScope::Project(b.project.as_ref().unwrap().id), 10)
            .await;

        // The sessions stay alive throughout: only the subagents went quiet.
        env.wait(9, &[&a, &b]).await;
        assert!(env.stalls().await.is_empty());
        env.wait(1, &[&a, &b]).await;
        let got = env.stalls().await;
        assert_eq!(
            kinds(&got),
            vec![(StallKind::Delegation, theirs.id.as_uuid())]
        );
        assert_eq!(got[0].minutes, 10);
        assert_eq!(got[0].since, T0);
        // The default is 30 minutes.
        env.wait(20, &[&a, &b]).await;
        assert_eq!(
            kinds(&env.stalls().await),
            vec![
                (StallKind::Delegation, mine.id.as_uuid()),
                (StallKind::Delegation, theirs.id.as_uuid())
            ]
        );
        // Activity, lost or done takes it out.
        env.act(&a, "ag-1").await;
        env.store()
            .release_delegation(theirs.id, env.clock.now())
            .await
            .unwrap();
        assert!(env.stalls().await.is_empty());
    }
);

store_matrix!(
    a_claimed_task_stalls_on_its_latest_activity,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session(PROJECT).await;
        let t = env.claimed(&a).await;
        env.wait(29, &[]).await;
        assert!(env.stalls().await.is_empty());
        // A progress post resets it.
        env.state
            .messages
            .send(
                &axle::domain::Actor::Agent(a.agent.id, a.session.id),
                NewMessage {
                    to: Address::Task(t.id),
                    subject: None,
                    body: "halfway".into(),
                    importance: axle::domain::Importance::Normal,
                    reply_to: None,
                },
            )
            .await
            .unwrap();
        env.wait(29, &[]).await;
        assert!(env.stalls().await.is_empty(), "29 minutes after the post");
        env.wait(1, &[]).await;
        let got = env.stalls().await;
        assert_eq!(kinds(&got), vec![(StallKind::Task, t.id.as_uuid())]);
        assert_eq!(got[0].since, T0 + Duration::minutes(29));
        // The owner session's activity (a hook event or an MCP call) also counts.
        env.wait(0, &[&a]).await;
        assert!(env.stalls().await.is_empty());
        // Only claimed tasks stall: once released (open), it does not.
        env.wait(40, &[]).await;
        assert_eq!(env.stalls().await.len(), 1);
        env.state.tasks.force_release(t.id).await.unwrap();
        assert!(env.stalls().await.is_empty());
    }
);

store_matrix!(needs_you_history_is_not_activity, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let a = env.session(PROJECT).await;
    let t = env.claimed(&a).await;
    env.wait(31, &[]).await;
    let since = env.stalls().await[0].since;
    // Hiding the stalled card records an event on the task; the stall stays as it was,
    // so a dismissal (fingerprint: the last activity) keeps applying.
    for kind in [
        axle::domain::TaskEventKind::NeedsYouHidden,
        axle::domain::TaskEventKind::NeedsYouRestored,
    ] {
        env.store()
            .append_task_event(&axle::domain::TaskEvent {
                id: uuid::Uuid::now_v7(),
                task_id: t.id,
                at: env.clock.now(),
                actor: axle::domain::Actor::Human,
                kind,
                note: None,
                payload: None,
            })
            .await
            .unwrap();
    }
    let got = env.stalls().await;
    assert_eq!(kinds(&got), vec![(StallKind::Task, t.id.as_uuid())]);
    assert_eq!(got[0].since, since);
});

// Stalls read a task's events newest first, a page at a time: Needs you events filling more
// than a page still leave the last real activity as the stall's start.
store_matrix!(
    needs_you_history_beyond_a_page_is_not_activity,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session(PROJECT).await;
        let t = env.claimed(&a).await;
        env.wait(31, &[]).await;
        let since = env.stalls().await[0].since;
        for i in 0..45 {
            env.clock.advance(Duration::seconds(1));
            let kind = if i % 2 == 0 {
                axle::domain::TaskEventKind::NeedsYouHidden
            } else {
                axle::domain::TaskEventKind::NeedsYouRestored
            };
            env.store()
                .append_task_event(&axle::domain::TaskEvent {
                    id: uuid::Uuid::now_v7(),
                    task_id: t.id,
                    at: env.clock.now(),
                    actor: axle::domain::Actor::Human,
                    kind,
                    note: None,
                    payload: None,
                })
                .await
                .unwrap();
        }
        let got = env.stalls().await;
        assert_eq!(kinds(&got), vec![(StallKind::Task, t.id.as_uuid())]);
        assert_eq!(got[0].since, since);
    }
);

store_matrix!(release_and_redispatch_act_on_stalled_work, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let a = env.session(PROJECT).await;
    let t = env.claimed(&a).await;
    let d = env.dispatch(&a, "c1").await;
    assert_eq!(d.task_id, Some(t.id), "linked to the only claimed task");
    let loose = {
        // A second session's dispatch, with no task to link.
        let b = env.session(OTHER).await;
        env.dispatch(&b, "c9").await
    };

    // Re-dispatch: a high-importance note from the human in the task's thread.
    redispatch(env.store(), &env.state.messages, d.id, env.clock.now())
        .await
        .unwrap();
    let thread = env.store().task_thread(t.id).await.unwrap();
    let note = thread.last().unwrap();
    assert_eq!(note.kind, MessageKind::Message);
    assert_eq!(note.importance, axle::domain::Importance::High);
    assert_eq!(note.from, axle::domain::Actor::Human);
    assert!(
        note.body.contains(&format!(
            "Re-dispatch this delegation: `delegation_get {}`",
            d.id
        )),
        "{}",
        note.body
    );
    assert!(
        !note.body.contains("review"),
        "no agent text in the human's note"
    );
    // Without a task, it goes to the dispatching agent.
    redispatch(env.store(), &env.state.messages, loose.id, env.clock.now())
        .await
        .unwrap();

    // Release: a delegation is marked lost (once); a task is released.
    release(
        env.store(),
        &env.state.tasks,
        StallKind::Delegation,
        d.id.as_uuid(),
        env.clock.now(),
    )
    .await
    .unwrap();
    let got = env
        .store()
        .get_delegation(d.id, env.clock.now())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got.status, DelegationStatus::Lost);
    assert!(
        release(
            env.store(),
            &env.state.tasks,
            StallKind::Delegation,
            d.id.as_uuid(),
            env.clock.now(),
        )
        .await
        .is_err()
    );
    release(
        env.store(),
        &env.state.tasks,
        StallKind::Task,
        t.id.as_uuid(),
        env.clock.now(),
    )
    .await
    .unwrap();
    let task = env.store().get_task(t.id).await.unwrap().unwrap();
    assert_eq!(task.status, axle::domain::TaskStatus::Open);
});

store_matrix!(
    a_finished_task_closes_its_delegations_and_never_stalls_them,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store);
        let a = env.session(PROJECT).await;
        let t = env.claimed(&a).await;
        let d = env.dispatch(&a, "c1").await;
        assert_eq!(d.task_id, Some(t.id));
        env.act(&a, "ag-1").await;
        // An unlinked delegation of another session is not touched.
        let b = env.session(OTHER).await;
        let loose = env.dispatch(&b, "c9").await;

        env.wait(1, &[&a]).await;
        env.state
            .tasks
            .complete(
                &a,
                t.id,
                Completion {
                    summary: "shipped".into(),
                    ..Completion::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(
            env.store().get_task(t.id).await.unwrap().unwrap().status,
            TaskStatus::Done
        );
        let got = env
            .store()
            .get_delegation(d.id, env.clock.now())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got.status, DelegationStatus::Done);
        assert_eq!(got.finished_at, Some(env.clock.now()));
        let other = env
            .store()
            .get_delegation(loose.id, env.clock.now())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(other.status, DelegationStatus::Active);
        env.wait(60, &[&a, &b]).await;
        assert_eq!(
            kinds(&env.stalls().await),
            vec![(StallKind::Delegation, loose.id.as_uuid())]
        );

        // Cancelling a task closes its delegations too.
        let t2 = env.claimed(&b).await;
        let d2 = env.dispatch(&b, "c10").await;
        assert_eq!(d2.task_id, Some(t2.id));
        env.state.tasks.cancel(Caller::Human, t2.id).await.unwrap();
        let got = env
            .store()
            .get_delegation(d2.id, env.clock.now())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got.status, DelegationStatus::Done);
    }
);

store_matrix_raw!(
    a_delegation_of_finished_work_left_open_is_not_a_stall,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        let env = Env::new(store);
        let a = env.session(PROJECT).await;
        let t = env.claimed(&a).await;
        let d = env.dispatch(&a, "c1").await;
        env.act(&a, "ag-1").await;
        env.state
            .tasks
            .complete(
                &a,
                t.id,
                Completion {
                    summary: "shipped".into(),
                    ..Completion::default()
                },
            )
            .await
            .unwrap();
        // A row written before a task's outcome closed its delegations: still `active`.
        raw.execute(&format!(
            "UPDATE delegations SET status = 'active', finished_at = NULL WHERE id = '{}'",
            d.id
        ))
        .await;
        env.wait(60, &[&a]).await;
        let open = env.store().open_delegations(env.clock.now()).await.unwrap();
        assert_eq!(open.len(), 1, "still stored open");
        assert!(env.stalls().await.is_empty(), "its task is done");
    }
);

store_matrix!(a_delegation_whose_pr_merged_is_not_a_stall, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store);
    let a = env.session(PROJECT).await;
    let t = env.claimed(&a).await;
    let d = env.dispatch(&a, "c1").await;
    assert_eq!(d.task_id, Some(t.id));
    env.act(&a, "ag-1").await;
    env.state
        .delivery
        .link_pr(
            Caller::Agent(&a),
            t.id,
            "https://github.com/reyemtech/axle/pull/12",
        )
        .await
        .unwrap();
    env.wait(31, &[&a]).await;
    let delegation_stalls = |s: Vec<Stall>| {
        s.into_iter()
            .filter(|s| s.kind == StallKind::Delegation)
            .map(|s| s.id)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        delegation_stalls(env.stalls().await),
        vec![d.id.as_uuid()],
        "an open PR: still stalls"
    );
    let merged_at = env.clock.now();
    env.store()
        .update_pr_snapshot(
            &PrSnapshot {
                repo: "reyemtech/axle".into(),
                number: 12,
                state: PrState::Merged,
                title: "Change".into(),
                head_ref: "feat/x".into(),
                head_sha: "aa1".into(),
                base_ref: "main".into(),
                default_branch: Some("main".into()),
                merged_at: Some(merged_at),
                merge_commit_sha: Some("bb2".into()),
                mergeable: None,
                opened_at: None,
            },
            merged_at,
        )
        .await
        .unwrap()
        .expect("the task holds the PR");
    assert!(delegation_stalls(env.stalls().await).is_empty());
});
